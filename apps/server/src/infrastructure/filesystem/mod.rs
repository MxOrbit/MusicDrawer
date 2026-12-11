pub mod activity;
pub mod archive;
mod directory;
pub mod duplicate_delete;
pub mod links;
mod lyrics;
pub mod release_archive;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fd::AsFd;
use rustix::fs::{self, FileType, RenameFlags, Stat};
use rustix::io::Errno;
use serde::{Deserialize, Serialize};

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
#[derive(Debug, Serialize, Deserialize)]
pub struct Intent {
    path: String,
    ancestors: Vec<DirectoryId>,
    audio: FileMove,
    lyrics: Option<FileMove>,
    #[serde(default)]
    leaves_shared_lyrics: bool,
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

#[derive(Debug, Serialize, Deserialize)]
struct FileMove {
    source: String,
    destination: String,
    identity: FileIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    device: u64,
    inode: u64,
    size: u64,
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
        target: &PinnedDirectory,
    ) -> Result<Observation> {
        let source = stat(directory, &self.source)?;
        let destination = stat(target, &self.destination)?;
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

fn denied_path(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<Errno>(),
        Some(&Errno::NOENT | &Errno::NOTDIR | &Errno::LOOP)
    )
}

pub(crate) fn entry_exists(root: &Path, path: &str) -> Result<bool> {
    let (parent, name) = open_parent(root, path)?;
    Ok(stat(&parent, name)?.is_some())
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
    let failed = |reason| {
        Ok(Decision::Done(item(
            path,
            "",
            ItemStatus::Failed,
            Some(reason),
            media,
        )))
    };
    if split_path(path).is_none() {
        return failed("invalid_path");
    }
    let (directory, source) = match open_parent(root, path) {
        Ok(opened) => opened,
        Err(error) if denied_path(&error) => return failed("invalid_path"),
        Err(error) => return Err(error),
    };
    let Some(source_stat) = stat(&directory, source)? else {
        return failed("source_missing");
    };
    let Some(identity) = FileIdentity::of(&source_stat) else {
        let reason = match FileType::from_raw_mode(source_stat.st_mode) {
            FileType::Symlink => "symlink",
            _ => "not_regular_file",
        };
        return failed(reason);
    };
    if expected.is_some_and(|expected| *expected != identity) {
        return failed("source_changed");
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
    audio: FileMove,
) -> Result<Decision> {
    let skip = |reason| {
        Ok(Decision::Done(item(
            path,
            path,
            ItemStatus::Skipped,
            Some(reason),
            media,
        )))
    };
    let source = &audio.source;
    let destination = &audio.destination;
    if let Some(target) = target
        && stat(target, destination)?.is_some()
    {
        return skip("destination_exists");
    }

    let sidecars = Sidecars::inspect(directory, source, target, destination)?;
    if !sidecars.destination_lyrics.is_empty() {
        return skip("destination_exists");
    }

    let lyrics = match sidecars.source_lyrics.as_slice() {
        [] => None,
        [lyric] => {
            let Some(lyric_identity) = stat(directory, lyric)?.as_ref().and_then(FileIdentity::of)
            else {
                return skip("lyrics_conflict");
            };
            if sidecars.source_shared {
                None
            } else if sidecars.destination_shared || lyric_identity == audio.identity {
                return skip("lyrics_conflict");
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
        _ => return skip("lyrics_conflict"),
    };

    Ok(Decision::Move(Intent {
        path: path.into(),
        ancestors: directory.ancestors.clone(),
        audio,
        lyrics,
        leaves_shared_lyrics: sidecars.source_shared,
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
    let Some(directory) = reopen(root, parent, &intent.ancestors)? else {
        return Ok(item(
            &intent.path,
            "",
            ItemStatus::Failed,
            Some("rename_conflict"),
            &intent.media,
        ));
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
        source == intent.audio.source && valid_move(&intent.audio, false, same_directory),
        "invalid audio move"
    );
    if let Some(lyric) = &intent.lyrics {
        ensure!(
            valid_move(lyric, true, same_directory)
                && lyric.identity != intent.audio.identity
                && lyrics::same_stem(&lyric.source, source)
                && lyrics::same_stem(&lyric.destination, &intent.audio.destination),
            "invalid lyric move"
        );
    }
    Ok(())
}

fn reopen(root: &Path, parent: &str, ancestors: &[DirectoryId]) -> Result<Option<PinnedDirectory>> {
    match open_directory(root, parent) {
        Ok(dir) if dir.ancestors == ancestors => Ok(Some(dir)),
        Ok(_) => Ok(None),
        Err(error) if denied_path(&error) => Ok(None),
        Err(error) => Err(error),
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
        (directory, target)
    } else {
        (target, directory)
    };
    activity::lock_move_directory(first)?;
    if !same_dir {
        activity::lock_move_directory(second)?;
    }
    let sync = || -> Result<()> {
        fs::fsync(target)?;
        if !same_dir {
            fs::fsync(directory)?;
        }
        Ok(())
    };
    let directory_conflict = || -> Result<Option<JobItem>> {
        let source_ok = reopen(root, source_parent, &directory.ancestors)?.is_some();
        let dest_ok = reopen(root, parent, &target.ancestors)?.is_some();
        if source_ok && dest_ok {
            return Ok(None);
        }
        let source_matches = source_ok
            && intent
                .audio
                .identity
                .matches(directory, &intent.audio.source)?;
        let dest_matches = dest_ok
            && intent
                .audio
                .identity
                .matches(target, &intent.audio.destination)?;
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
        Ok(Some(item(
            &intent.path,
            actual,
            ItemStatus::Failed,
            Some(reason),
            &intent.media,
        )))
    };

    let mut operation_error = None;
    let mut input_guards = Vec::new();
    for step in 0..=2 {
        if let Some(conflict) = directory_conflict()? {
            return Ok(conflict);
        }
        let audio = intent.audio.observe(directory, target)?;
        if published_only && audio.source_matches && !audio.destination_matches {
            return Err(UnpublishedMove.into());
        }
        let lyrics = intent
            .lyrics
            .as_ref()
            .map(|plan| plan.observe(directory, target))
            .transpose()?;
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
        let blocked = |reason| {
            if all_at_source {
                result(ItemStatus::Skipped, Some(reason))
            } else {
                result(ItemStatus::Failed, Some(reasons.incomplete))
            }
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
            return Ok(result(ItemStatus::Failed, Some(reason)));
        }
        if audio.position == Position::Occupied || lyric_position == Position::Occupied {
            return Ok(blocked("destination_exists"));
        }
        if audio.position == Position::Moved && lyric_position == Position::Moved {
            sync()?;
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
        if let Some(error) = operation_error {
            if error == Errno::XDEV {
                return Ok(blocked("cross_device"));
            }
            if error == Errno::EXIST {
                return Ok(blocked("destination_exists"));
            }
            let reason = if all_at_source {
                reasons.failed
            } else {
                reasons.incomplete
            };
            return Ok(result(ItemStatus::Failed, Some(reason)));
        }

        if step == 2 {
            return Ok(result(ItemStatus::Failed, Some(reasons.incomplete)));
        }

        let sidecars = Sidecars::inspect(
            directory,
            &intent.audio.source,
            Some(target),
            &intent.audio.destination,
        )?;
        // Other LRC extension spellings can occupy the destination on case-sensitive filesystems.
        if !sidecars.destination_lyrics.is_empty()
            && (intent.lyrics.is_none() || lyric_position == Position::Ready)
        {
            return Ok(blocked("destination_exists"));
        }
        if let Some(plan) = &intent.lyrics {
            if lyric_position == Position::Ready
                && (sidecars.source_shared
                    || sidecars.destination_shared
                    || sidecars.source_lyrics.as_slice() != [plan.source.as_str()])
            {
                return Ok(blocked("lyrics_conflict"));
            }
            if lyric_position == Position::Moved
                && (!sidecars.source_lyrics.is_empty()
                    || sidecars.destination_lyrics.len() != 1
                    || lyrics::has_other_audio(target, &intent.audio.destination)?
                    || lyrics::has_other_audio(directory, &intent.audio.source)?)
            {
                return Ok(blocked("lyrics_conflict"));
            }
        } else if !sidecars.source_lyrics.is_empty() && !sidecars.source_shared {
            return Ok(blocked("lyrics_conflict"));
        }

        let plan = if audio.position == Position::Ready {
            &intent.audio
        } else {
            intent.lyrics.as_ref().expect("only the lyrics remain")
        };

        // Reopen the path to catch replaced ancestors since this directory was pinned.
        if let Some(conflict) = directory_conflict()? {
            return Ok(conflict);
        }
        if plan.observe(directory, target)?.position != Position::Ready {
            // Reconcile again after a concurrent change to the entries.
            continue;
        }
        if all_at_source && input_guards.is_empty() {
            for file in std::iter::once(&intent.audio).chain(&intent.lyrics) {
                let path = relative_path(source_parent, &file.source);
                match activity::try_guard(root, &path, Some(&file.identity))? {
                    activity::GuardResult::Ready(guard) => input_guards.push(guard),
                    activity::GuardResult::Busy => return Err(activity::MoveBusy.into()),
                    activity::GuardResult::Changed => {
                        return Ok(result(ItemStatus::Failed, Some(reasons.conflict)));
                    }
                }
            }
        }
        if let Some(guard) = input_guards.get(usize::from(audio.position == Position::Moved))
            && !guard.recheck()?
        {
            return Ok(blocked(reasons.conflict));
        }
        if let Some(conflict) = directory_conflict()? {
            return Ok(conflict);
        }

        match fs::renameat_with(
            directory,
            plan.source.as_str(),
            target,
            plan.destination.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => sync()?,
            Err(error) => operation_error = Some(error),
        }
    }
    unreachable!("the last loop iteration reports a terminal outcome")
}

fn valid_move(plan: &FileMove, lyrics: bool, same_directory: bool) -> bool {
    let source = Path::new(&plan.source);
    let destination = Path::new(&plan.destination);
    valid_name(&plan.source)
        && valid_name(&plan.destination)
        && (!same_directory || plan.source != plan.destination)
        && if lyrics {
            source
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("lrc"))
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
