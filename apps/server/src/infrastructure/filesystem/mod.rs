mod directory;
mod lyrics;

use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::fd::AsFd;
use rustix::fs::{self, FileType, FlockOperation, RenameFlags, Stat};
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
pub enum Decision {
    Done(JobItem),
    Move(Intent),
}

/// Durable intent. Persist it before calling `apply`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Intent {
    path: String,
    ancestors: Vec<DirectoryId>,
    audio: FileMove,
    lyrics: Option<FileMove>,
    media: Media,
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
    /// Capture the identity of the open audio file that supplied the tags.
    pub fn from_file(file: &impl AsFd) -> Result<Self> {
        Self::of(&fs::fstat(file)?).context("expected a regular music file")
    }

    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
    fn of(stat: &Stat) -> Option<Self> {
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
    fn observe(&self, directory: &PinnedDirectory) -> Result<Observation> {
        let source = stat(directory, &self.source)?;
        let destination = stat(directory, &self.destination)?;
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
        media: Some(media.clone()),
    }
}

fn denied_path(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<Errno>(),
        Some(&Errno::NOENT | &Errno::NOTDIR | &Errno::LOOP)
    )
}

pub fn identity(root: &Path, path: &str) -> Result<FileIdentity> {
    let (directory, name) = open_parent(root, path)?;
    stat(&directory, name)?
        .as_ref()
        .and_then(FileIdentity::of)
        .context("expected a regular music file")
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
    if stat(&directory, &destination)?.is_some() {
        return done(ItemStatus::Skipped, Some("destination_exists"));
    }

    let sidecars = Sidecars::inspect(&directory, source, &destination)?;
    if !sidecars.destination_lyrics.is_empty() {
        return done(ItemStatus::Skipped, Some("destination_exists"));
    }

    let lyrics = match sidecars.source_lyrics.as_slice() {
        [] => None,
        [lyric] => {
            let Some(lyric_identity) = stat(&directory, lyric)?.as_ref().and_then(FileIdentity::of)
            else {
                return done(ItemStatus::Skipped, Some("lyrics_conflict"));
            };
            if sidecars.source_shared {
                None
            } else if sidecars.destination_shared || lyric_identity == identity {
                return done(ItemStatus::Skipped, Some("lyrics_conflict"));
            } else {
                let lyric_destination = Path::new(&destination)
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
        _ => return done(ItemStatus::Skipped, Some("lyrics_conflict")),
    };

    Ok(Decision::Move(Intent {
        path: path.into(),
        ancestors: directory.ancestors,
        audio: FileMove {
            source: source.into(),
            destination,
            identity,
        },
        lyrics,
        media: media.clone(),
    }))
}

/// Replay a persisted intent. An empty `actual_path` means the audio's location
/// could not be verified. Keep the intent on an I/O error so it can be retried.
pub fn apply(root: &Path, intent: &Intent) -> Result<JobItem> {
    let (parent, source) = split_path(&intent.path).context("invalid rename intent path")?;
    ensure!(
        source == intent.audio.source && valid_move(&intent.audio, false),
        "invalid audio move in rename intent"
    );
    if let Some(lyrics) = &intent.lyrics {
        ensure!(
            valid_move(lyrics, true)
                && lyrics.identity != intent.audio.identity
                && lyrics.source != intent.audio.source
                && lyrics.destination != intent.audio.destination
                && lyrics::same_stem(&lyrics.source, source)
                && lyrics::same_stem(&lyrics.destination, &intent.audio.destination),
            "invalid lyric move in rename intent"
        );
    }

    let directory_conflict = || {
        item(
            &intent.path,
            "",
            ItemStatus::Failed,
            Some("rename_conflict"),
            &intent.media,
        )
    };
    let (directory, _) = match open_parent(root, &intent.path) {
        Ok(opened) => opened,
        Err(error) if denied_path(&error) => return Ok(directory_conflict()),
        Err(error) => return Err(error),
    };
    if directory.ancestors != intent.ancestors {
        return Ok(directory_conflict());
    }
    // Serialize application renames in the same directory, including ownership scans.
    fs::flock(&directory, FlockOperation::LockExclusive).context("lock rename directory")?;

    let mut operation_error = None;
    for step in 0..=2 {
        match open_parent(root, &intent.path) {
            Ok((current, _)) if current.ancestors == intent.ancestors => {}
            Ok(_) => return Ok(directory_conflict()),
            Err(error) if denied_path(&error) => return Ok(directory_conflict()),
            Err(error) => return Err(error),
        }
        let audio = intent.audio.observe(&directory)?;
        let lyrics = intent
            .lyrics
            .as_ref()
            .map(|plan| plan.observe(&directory))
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
            (false, true) if parent.is_empty() => intent.audio.destination.clone(),
            (false, true) => format!("{parent}/{}", intent.audio.destination),
            _ => String::new(),
        };
        let result =
            |status, reason| item(&intent.path, &actual_path, status, reason, &intent.media);
        let blocked = |reason| {
            if all_at_source {
                result(ItemStatus::Skipped, Some(reason))
            } else {
                result(ItemStatus::Failed, Some("rename_incomplete"))
            }
        };

        if audio.position == Position::Conflict || lyric_position == Position::Conflict {
            let reason = if audio.destination_matches
                || lyrics
                    .as_ref()
                    .is_some_and(|value| value.destination_matches)
            {
                "rename_incomplete"
            } else {
                "rename_conflict"
            };
            return Ok(result(ItemStatus::Failed, Some(reason)));
        }
        if audio.position == Position::Occupied || lyric_position == Position::Occupied {
            return Ok(blocked("destination_exists"));
        }
        if audio.position == Position::Moved && lyric_position == Position::Moved {
            fs::fsync(&directory).context("sync renamed music directory")?;
            return Ok(result(ItemStatus::Updated, None));
        }
        if let Some(error) = operation_error {
            if error == Errno::EXIST {
                return Ok(blocked("destination_exists"));
            }
            let reason = if all_at_source {
                "rename_failed"
            } else {
                "rename_incomplete"
            };
            return Ok(result(ItemStatus::Failed, Some(reason)));
        }

        if step == 2 {
            return Ok(result(ItemStatus::Failed, Some("rename_incomplete")));
        }

        let sidecars =
            Sidecars::inspect(&directory, &intent.audio.source, &intent.audio.destination)?;
        if let Some(plan) = &intent.lyrics {
            if lyric_position == Position::Ready
                && (sidecars.source_shared
                    || sidecars.destination_shared
                    || sidecars.source_lyrics.as_slice() != [plan.source.as_str()]
                    || !sidecars.destination_lyrics.is_empty())
            {
                return Ok(blocked("lyrics_conflict"));
            }
        } else if !sidecars.destination_lyrics.is_empty() {
            return Ok(blocked("destination_exists"));
        }

        let plan = if audio.position == Position::Ready {
            &intent.audio
        } else {
            intent.lyrics.as_ref().expect("only the lyrics remain")
        };

        // Reopen the path to catch replaced ancestors since this directory was pinned.
        match open_parent(root, &intent.path) {
            Ok((current, _)) if current.ancestors == intent.ancestors => {}
            Ok(_) => return Ok(directory_conflict()),
            Err(error) if denied_path(&error) => return Ok(directory_conflict()),
            Err(error) => return Err(error),
        }
        if plan.observe(&directory)?.position != Position::Ready {
            // Reconcile again after a concurrent change to the entries.
            continue;
        }

        match fs::renameat_with(
            &directory,
            plan.source.as_str(),
            &directory,
            plan.destination.as_str(),
            RenameFlags::NOREPLACE,
        ) {
            Ok(()) => fs::fsync(&directory).context("sync rename before advancing intent")?,
            Err(error) => operation_error = Some(error),
        }
    }
    unreachable!("the last loop iteration reports a terminal outcome")
}

fn valid_move(plan: &FileMove, lyrics: bool) -> bool {
    let source = Path::new(&plan.source);
    let destination = Path::new(&plan.destination);
    valid_name(&plan.source)
        && valid_name(&plan.destination)
        && plan.source != plan.destination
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
