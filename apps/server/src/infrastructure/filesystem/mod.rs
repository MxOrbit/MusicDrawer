pub mod activity;
pub mod album_copy;
pub mod archive;
pub(crate) mod attachments;
pub(crate) mod cue;
mod directory;
pub mod duplicate_delete;
pub(crate) mod image_quality;
pub mod links;
pub(crate) mod lyrics;
pub(crate) mod merge_audio;
pub mod release_archive;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fd::AsFd;
use rustix::fs::{self, FileType, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

use crate::application::diagnostics::error_message;
use crate::application::queue::check_cancelled;
use crate::domain::diagnostics::FileErrorStage;
use crate::domain::jobs::{ItemStatus, JobItem, RenameOptions};
use crate::domain::media::Media;
use crate::domain::music_unit::lyric_suffix;
use crate::domain::organization::{RenameName, rename_name};
use crate::infrastructure::audio::is_music;
use crate::infrastructure::discovery::ReadChanged;

pub(crate) use directory::{DirectoryId, PinnedDirectory, open_directory, open_parent};
use directory::{split_path, stat, valid_name};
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
    #[serde(default, with = "entries")]
    lyrics: Vec<FileMove>,
    #[serde(default)]
    leaves_shared_lyrics: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    merge: Option<merge_audio::Settings>,
    media: Media,
}

impl Intent {
    fn legacy_lyric_pair(&self) -> bool {
        let [entry] = self.lyrics.as_slice() else {
            return false;
        };
        entry.changed.is_none() && bare_lrc(&self.audio.destination, &entry.destination)
    }

    pub fn source_path(&self) -> &str {
        &self.path
    }

    pub fn target_path(&self) -> String {
        let parent = self.path.rsplit_once('/').map_or("", |(parent, _)| parent);
        relative_path(parent, &self.audio.destination)
    }

    pub(crate) fn lyric_moves(&self, parent: &str) -> Vec<(String, String, FileIdentity)> {
        if self.leaves_shared_lyrics || self.merge.as_ref().is_some_and(|m| m.has_shared_lyrics()) {
            return Vec::new();
        }
        let source = self.path.rsplit_once('/').map_or("", |(parent, _)| parent);
        self.lyrics
            .iter()
            .map(|lyric| {
                (
                    relative_path(source, &lyric.source),
                    relative_path(parent, &lyric.destination),
                    lyric.identity.clone(),
                )
            })
            .collect()
    }

    /// Paths actually moved by this operation, including all paired lyrics.
    pub(crate) fn affected_paths(&self, destination_parent: &str) -> Vec<String> {
        let source_parent = self.path.rsplit_once('/').map_or("", |(p, _)| p);
        let mut paths = vec![
            self.path.clone(),
            relative_path(destination_parent, &self.audio.destination),
        ];
        if let Some(merge) = &self.merge
            && merge.has_shared_lyrics()
        {
            for (source, destination) in merge.shared_paths() {
                paths.push(relative_path(source_parent, source));
                paths.push(relative_path(destination_parent, destination));
            }
            return paths;
        }
        for lyric in &self.lyrics {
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

    pub(crate) fn retire_unpublished(&self, root: &Path) -> Result<bool> {
        if self.merge.is_none() {
            return Ok(self.activity(root).is_ok());
        }
        merge_audio::Intent(archive::Intent::from_rename(self)?).retire_unpublished(root)
    }

    fn activity_at(
        &self,
        root: &Path,
        target_parent: &str,
    ) -> Result<(activity::WriteEvidence, bool)> {
        let (source_parent, _) = split_path(&self.path).context("invalid move source")?;
        validate_move(self, source_parent == target_parent)?;
        let directory = reopen(root, source_parent, &self.ancestors)?
            .context("move source directory changed")?;
        let mut stale = false;
        let paths = std::iter::once(&self.audio)
            .chain(&self.lyrics)
            .map(|entry| {
                let current =
                    stat(&directory, &entry.source)?.context("move source unavailable")?;
                let observed =
                    FileIdentity::of(&current).context("move source file unavailable")?;
                ensure!(
                    entry.identity.same_file(&observed),
                    "move source file replaced"
                );
                stale |= entry.identity != observed || !entry.unchanged(&current);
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changed: Option<(i64, i64)>,
}

mod entries {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Entries<T> {
        Many(Vec<T>),
        Legacy(Option<T>),
    }

    pub(super) fn deserialize<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Vec<T>, D::Error> {
        Ok(match Entries::deserialize(deserializer)? {
            Entries::Many(values) => values,
            Entries::Legacy(value) => value.into_iter().collect(),
        })
    }

    pub(super) fn serialize<T: Serialize, S: Serializer>(
        values: &[T],
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match values {
            [] => serializer.serialize_none(),
            [value] => value.serialize(serializer),
            _ => values.serialize(serializer),
        }
    }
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
    source_changed: bool,
    destination_matches: bool,
}

impl FileMove {
    fn unchanged(&self, entry: &Stat) -> bool {
        self.changed
            .is_none_or(|stamp| stamp == merge_audio::ctime(entry))
    }

    fn changed_in_place(&self, entry: &Stat) -> bool {
        self.changed.is_some()
            && FileIdentity::of(entry).is_some_and(|identity| {
                self.identity.same_file(&identity)
                    && (identity != self.identity || !self.unchanged(entry))
            })
    }

    fn locked_input_matches(&self, guard: &activity::FileGuard) -> Result<bool> {
        let current = fs::fstat(guard.file())?;
        Ok(self.unchanged(&current)
            && FileIdentity::of(&current).as_ref() == Some(&self.identity)
            && guard.recheck()?)
    }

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
            (true, _) if source.as_ref().is_some_and(|entry| !self.unchanged(entry)) => {
                Position::Conflict
            }
            (true, false) if destination.is_none() => Position::Ready,
            (true, false) => Position::Occupied,
            (false, true) if source.is_none() => Position::Moved,
            _ => Position::Conflict,
        };
        Ok(Observation {
            position,
            source_matches,
            source_changed: source
                .as_ref()
                .is_some_and(|entry| self.changed_in_place(entry)),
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
            changed: Some(merge_audio::ctime(&source_stat)),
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

    let mut lyrics = match capture_lyrics(path, directory, &audio, &sidecars.source_lyrics)? {
        Ok(entries) => entries,
        Err(error) => return skip("lyrics_conflict", error),
    };
    if target.is_some_and(|target| target.id() == directory.id())
        && lyrics
            .iter()
            .any(|entry| lyrics::matches(destination, &entry.source))
    {
        return skip(
            "lyrics_conflict",
            anyhow::anyhow!("Overlapping lyric names for {path:?} and {target_path:?}"),
        );
    }
    if sidecars.destination_shared && !lyrics.is_empty() {
        return skip(
            "lyrics_conflict",
            anyhow::anyhow!(
                "Lyric destinations for {target_path:?} would be shared with another track"
            ),
        );
    }
    let merge = if sidecars.source_shared && !lyrics.is_empty() {
        Some(merge_audio::Settings::new(
            target_parent,
            false,
            std::mem::take(&mut lyrics),
        ))
    } else {
        None
    };

    Ok(Decision::Move(Intent {
        path: path.into(),
        ancestors: directory.ancestors.clone(),
        audio,
        lyrics,
        leaves_shared_lyrics: false,
        merge,
        media: media.clone(),
    }))
}

fn capture_lyrics(
    path: &str,
    directory: &PinnedDirectory,
    audio: &FileMove,
    names: &[String],
) -> Result<Result<Vec<FileMove>>> {
    let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    let mut entries = Vec::with_capacity(names.len());
    let mut identities = std::collections::HashSet::from([audio.identity.inode_key()]);
    let mut destinations = std::collections::HashSet::new();
    for name in names {
        let source = relative_path(parent, name);
        let Some(destination) = lyrics::for_target(name, &audio.source, &audio.destination)
            .filter(|target| valid_name(name) && valid_name(target) && target.len() <= 255)
        else {
            return Ok(Err(anyhow::anyhow!("Invalid lyric mapping for {source:?}")));
        };
        let entry =
            stat(directory, name).with_context(|| format!("Inspect lyric source {source:?}"))?;
        let Some((entry, identity)) = entry
            .as_ref()
            .and_then(|entry| FileIdentity::of(entry).map(|id| (entry, id)))
        else {
            return Ok(Err(anyhow::anyhow!(
                "Lyric source {source:?} is missing or is not a regular file"
            )));
        };
        if !identities.insert(identity.inode_key())
            || !destinations.insert(merge_audio::normalized(&destination))
        {
            return Ok(Err(anyhow::anyhow!(
                "Ambiguous lyric identity or destination for {source:?}"
            )));
        }
        entries.push(FileMove {
            source: name.clone(),
            destination,
            identity,
            changed: Some(merge_audio::ctime(entry)),
        });
    }
    Ok(Ok(entries))
}

/// Replay a persisted intent. An empty `actual_path` means the audio's location
/// could not be verified. Keep the intent on an I/O error so it can be retried.
pub fn apply(root: &Path, intent: &Intent) -> Result<JobItem> {
    ensure!(
        intent.merge.is_none(),
        "Shared lyrics require a durable checkpoint"
    );
    apply_rename(root, intent, false)
}

pub(crate) fn apply_checkpointed(
    root: &Path,
    intent: &Intent,
    evidence: Option<&mut activity::WriteEvidence>,
    save: &mut dyn FnMut(&Intent) -> Result<()>,
) -> Result<JobItem> {
    if intent.merge.is_none() {
        return pending_move(apply(root, intent)?);
    }
    let plan = merge_audio::Intent(archive::Intent::from_rename(intent)?);
    let mut item = merge_audio::apply(root, &plan, evidence, &mut |next| save(&next.0.movement))?;
    match item.reason.as_deref() {
        Some("archive_conflict") => item.reason = Some(RENAME.conflict.into()),
        Some("archive_failed") => item.reason = Some(RENAME.failed.into()),
        _ => (),
    }
    Ok(item)
}

fn pending_move(item: JobItem) -> Result<JobItem> {
    if matches!(
        item.reason.as_deref(),
        Some("rename_incomplete" | "archive_incomplete")
    ) {
        return Err(merge_audio::Incomplete { item }.into());
    }
    Ok(item)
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
    pending_move(apply_rename(root, intent, true)?)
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
        source == intent.audio.source && valid_audio_move(&intent.audio, same_directory),
        "invalid audio move"
    );
    let mut identities = std::collections::HashSet::from([intent.audio.identity.inode_key()]);
    let mut targets = std::collections::HashSet::new();
    if let Some(merge) = &intent.merge {
        merge.validate(intent)?;
    }
    for (index, lyric) in intent.lyrics.iter().enumerate() {
        let original = intent
            .merge
            .as_ref()
            .and_then(|merge| merge.original(index))
            .unwrap_or(&lyric.source);
        ensure!(
            valid_name(&lyric.source)
                && valid_name(&lyric.destination)
                && (!same_directory || lyric.source != lyric.destination)
                && identities.insert(lyric.identity.inode_key())
                && targets.insert(merge_audio::normalized(&lyric.destination))
                && valid_lyric_target(
                    original,
                    source,
                    &intent.audio.destination,
                    &lyric.destination,
                    lyric.changed.is_none()
                ),
            "invalid lyric move"
        );
    }
    Ok(())
}

fn valid_lyric_target(
    original: &str,
    audio: &str,
    target: &str,
    destination: &str,
    legacy: bool,
) -> bool {
    valid_name(original)
        && lyrics::for_target(original, audio, target).is_some_and(|expected| {
            expected == destination
                || (legacy
                    && expected.eq_ignore_ascii_case(destination)
                    && destination.ends_with(".lrc"))
        })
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

fn matching_inputs(
    directory: &PinnedDirectory,
    intent: &Intent,
    observed: &[String],
    expected: &[&String],
) -> Result<bool> {
    if observed.iter().eq(expected.iter().copied()) {
        return Ok(true);
    }
    let ([entry], [actual], [planned]) = (intent.lyrics.as_slice(), observed, expected) else {
        return Ok(false);
    };
    Ok(entry.changed.is_none()
        && planned.eq_ignore_ascii_case(actual)
        && entry.identity.matches(directory, actual)?
        && entry.identity.matches(directory, planned)?)
}

fn bare_lrc(audio: &str, name: &str) -> bool {
    lyric_suffix(audio, name).is_some_and(|suffix| suffix.eq_ignore_ascii_case(".lrc"))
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
    let mut original_guards = Vec::new();
    for step in 0..=intent.lyrics.len() + 1 {
        if let Some(conflict) = directory_conflict()? {
            return Ok(with_rename_errno(conflict, operation_error.as_ref()));
        }
        let mut audio = intent
            .audio
            .observe(directory, source_parent, target, parent)?;
        let mut lyrics = intent
            .lyrics
            .iter()
            .map(|plan| plan.observe(directory, source_parent, target, parent))
            .collect::<Result<Vec<_>>>()?;
        if published_only
            && audio.source_matches
            && !audio.destination_matches
            && !lyrics.iter().any(|entry| entry.destination_matches)
        {
            return Err(UnpublishedMove.into());
        }
        if !published_only
            && audio.source_changed
            && !audio.destination_matches
            && lyrics
                .iter()
                .all(|entry| entry.source_matches && !entry.destination_matches)
        {
            return Err(ReadChanged.into());
        }
        if intent.merge.is_some() {
            for observed in std::iter::once(&mut audio).chain(&mut lyrics) {
                // Publishing this inode completes this half of the operation.
                // A later import at the original name remains untouched.
                if observed.destination_matches && !observed.source_matches {
                    observed.position = Position::Moved;
                }
            }
        }
        let complete = audio.position == Position::Moved
            && lyrics.iter().all(|entry| entry.position == Position::Moved);
        let all_at_source = audio.source_matches
            && !audio.destination_matches
            && lyrics
                .iter()
                .all(|observation| observation.source_matches && !observation.destination_matches);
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

        if audio.position == Position::Conflict
            || lyrics
                .iter()
                .any(|entry| entry.position == Position::Conflict)
        {
            let reason = if audio.destination_matches
                || lyrics.iter().any(|value| value.destination_matches)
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
            for (lyric, observation) in intent
                .lyrics
                .iter()
                .zip(&lyrics)
                .filter(|(_, observation)| observation.position == Position::Conflict)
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
        if audio.position == Position::Occupied
            || lyrics
                .iter()
                .any(|entry| entry.position == Position::Occupied)
        {
            let mut occupied = Vec::new();
            if audio.position == Position::Occupied {
                occupied.push(format!("Audio destination {dest_path:?} already exists"));
            }
            for (lyric, _) in intent
                .lyrics
                .iter()
                .zip(&lyrics)
                .filter(|(_, entry)| entry.position == Position::Occupied)
            {
                let path = relative_path(parent, &lyric.destination);
                occupied.push(format!("Lyric destination {path:?} already exists"));
            }
            let item = blocked(
                "destination_exists",
                anyhow::anyhow!("{}", occupied.join(". ")),
            );
            return Ok(with_rename_errno(item, operation_error.as_ref()));
        }
        if complete {
            if let Some(merge) = &intent.merge {
                if let Err(error) = merge.verify_parent(root, parent)? {
                    return Ok(blocked("destination_exists", error));
                }
                if let Some((reason, error)) = merge.verify_target(target, intent, true, None)? {
                    return Ok(blocked(
                        reason,
                        error.context(format!("Verify merge destination {dest_path:?}")),
                    ));
                }
            }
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
        // The ordinary move commits its audio and all exclusive lyrics as one
        // operation. Once audio is published, drain only those verified entries.
        // A staged copy or album merge requires the active plan to resume.
        if published_only && (intent.merge.is_some() || audio.position != Position::Moved) {
            let pending = intent
                .lyrics
                .iter()
                .zip(&lyrics)
                .filter(|(_, observation)| observation.position != Position::Moved)
                .map(|(lyric, _)| relative_path(parent, &lyric.destination))
                .collect::<Vec<_>>();
            return Ok(
                result(ItemStatus::Failed, Some(reasons.incomplete)).with_file_error(
                    FileErrorStage::Verify,
                    format!("Incomplete move to {dest_path:?}, pending lyrics {pending:?}"),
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

        if step > intent.lyrics.len() {
            return Ok(result(ItemStatus::Failed, Some(reasons.incomplete)).with_file_error(
                FileErrorStage::Verify,
                error_message(&anyhow::anyhow!("Move from {:?} to {dest_path:?} remained incomplete after rechecking the audio and lyric entries", intent.path)),
            ));
        }

        if intent.merge.is_none() {
            let mut sidecars = Sidecars::inspect(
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
            if audio.position == Position::Moved && intent.legacy_lyric_pair() {
                sidecars
                    .source_lyrics
                    .retain(|name| bare_lrc(&intent.audio.source, name));
                sidecars
                    .destination_lyrics
                    .retain(|name| bare_lrc(&intent.audio.destination, name));
            }
            let expected = |position| {
                let mut names = intent
                    .lyrics
                    .iter()
                    .zip(&lyrics)
                    .filter(|(_, entry)| entry.position == position)
                    .map(|(plan, _)| {
                        if position == Position::Ready {
                            &plan.source
                        } else {
                            &plan.destination
                        }
                    })
                    .collect::<Vec<_>>();
                names.sort_unstable();
                names
            };
            if !sidecars
                .destination_lyrics
                .iter()
                .eq(expected(Position::Moved))
            {
                let paths = sidecar_paths(parent, &sidecars.destination_lyrics);
                return Ok(blocked(
                    "destination_exists",
                    anyhow::anyhow!("Unexpected lyric destination entries: {paths:?}"),
                ));
            }
            if !(intent.leaves_shared_lyrics && sidecars.source_shared)
                && (!matching_inputs(
                    directory,
                    intent,
                    &sidecars.source_lyrics,
                    &expected(Position::Ready),
                )? || (!intent.lyrics.is_empty()
                    && (lyrics::has_other_audio(directory, &intent.audio.source)?
                        || lyrics::has_other_audio(target, &intent.audio.destination)?)))
            {
                let paths = sidecar_paths(source_parent, &sidecars.source_lyrics);
                return Ok(blocked(
                    "lyrics_conflict",
                    anyhow::anyhow!(
                        "Lyric ownership or entries changed from {:?} to {dest_path:?}: {paths:?}",
                        intent.path
                    ),
                ));
            }
            for lyric in &intent.lyrics {
                let owners = lyrics::owners(target, &lyric.destination)?;
                if owners.iter().any(|name| name != &intent.audio.destination) {
                    return Ok(blocked(
                        "lyrics_conflict",
                        anyhow::anyhow!(
                            "Lyric {:?} would belong to another track: {owners:?}",
                            lyric.destination
                        ),
                    ));
                }
            }
        }

        let entries =
            || std::iter::once((&intent.audio, &audio)).chain(intent.lyrics.iter().zip(&lyrics));
        let (plan, _) = entries()
            .find(|(_, entry)| entry.position == Position::Ready)
            .context("No ready entry in unfinished move")?;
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
        if input_guards.is_empty() {
            for (file, observation) in entries() {
                let path = if observation.position == Position::Moved {
                    relative_path(parent, &file.destination)
                } else {
                    relative_path(source_parent, &file.source)
                };
                match activity::try_guard(root, &path, Some(&file.identity))
                    .with_context(|| format!("Lock move input {path:?}"))?
                {
                    activity::GuardResult::Ready(guard) => input_guards.push(guard),
                    activity::GuardResult::Busy if !all_at_source => {
                        return Ok(blocked(
                            reasons.incomplete,
                            anyhow::anyhow!(
                                "Entry {path:?} is locked during partial move recovery"
                            ),
                        ));
                    }
                    activity::GuardResult::Busy => return Err(activity::MoveBusy::at(&path)),
                    activity::GuardResult::Changed => {
                        if all_at_source
                            && file.source == intent.audio.source
                            && stat(directory, &file.source)?
                                .as_ref()
                                .is_some_and(|entry| file.changed_in_place(entry))
                        {
                            return Err(ReadChanged.into());
                        }
                        return Ok(blocked(
                            reasons.conflict,
                            anyhow::anyhow!("Move input {path:?} changed before locking"),
                        ));
                    }
                }
            }
            if let Some(merge) = &intent.merge
                && audio.position == Position::Ready
            {
                match merge.guard_shared(root, source_parent)? {
                    Ok(guards) => original_guards = guards,
                    Err(error) => return Ok(blocked("lyrics_conflict", error)),
                }
            }
        }
        if let Some(merge) = &intent.merge {
            if let Err(error) = merge.verify_parent(root, parent)? {
                return Ok(blocked("destination_exists", error));
            }
            if let Some((reason, error)) = merge.verify_entries(
                directory,
                target,
                intent,
                audio.position == Position::Moved,
                &lyrics,
            )? {
                return Ok(blocked(
                    reason,
                    error.context(format!("Verify merge destination {dest_path:?}")),
                ));
            }
            for guard in &original_guards {
                if !guard.recheck()? {
                    return Ok(blocked(
                        "lyrics_conflict",
                        anyhow::anyhow!("Shared lyric changed before moving {source_path:?}"),
                    ));
                }
            }
        }
        if let Some(conflict) = directory_conflict()? {
            return Ok(conflict);
        }
        for ((file, entry), guard) in entries().zip(&input_guards) {
            if entry.position == Position::Ready && !file.locked_input_matches(guard)? {
                if all_at_source
                    && file.source == intent.audio.source
                    && stat(directory, &file.source)?
                        .as_ref()
                        .is_some_and(|entry| file.changed_in_place(entry))
                {
                    return Err(ReadChanged.into());
                }
                return Ok(blocked(
                    reasons.conflict,
                    anyhow::anyhow!(
                        "Locked input {:?} changed before moving to {destination_path:?}",
                        file.source
                    ),
                ));
            }
        }
        let latest = stat(directory, &plan.source)?;
        if all_at_source
            && audio.position == Position::Ready
            && latest
                .as_ref()
                .is_some_and(|entry| plan.changed_in_place(entry))
        {
            return Err(ReadChanged.into());
        }
        if latest.as_ref().and_then(FileIdentity::of).as_ref() != Some(&plan.identity)
            || !latest.as_ref().is_some_and(|entry| plan.unchanged(entry))
        {
            return Ok(blocked(
                reasons.conflict,
                anyhow::anyhow!("Move input {source_path:?} changed before publication"),
            ));
        }
        if audio.position == Position::Ready || intent.merge.is_some() {
            check_cancelled()?;
        }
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

fn valid_audio_move(plan: &FileMove, same_directory: bool) -> bool {
    let source = Path::new(&plan.source);
    let destination = Path::new(&plan.destination);
    valid_name(&plan.source)
        && valid_name(&plan.destination)
        && (!same_directory || plan.source != plan.destination)
        && source.extension() == destination.extension()
        && is_music(source)
        && is_music(destination)
}

#[cfg(test)]
mod tests;
