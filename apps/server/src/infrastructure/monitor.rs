use std::collections::HashMap;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use notify::{Config, RecommendedWatcher, RecursiveMode, Watcher};
use rustix::fs::{AtFlags, Stat, statat};
use rustix::io::Errno;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

use super::audio::{is_music, open_regular_file};
use super::discovery::{ReadChanged, ScanReadBusy};
use super::filesystem::{
    DirectoryId, FileIdentity, PinnedDirectory, activity, lyrics, open_directory, open_parent,
};
use crate::domain::{
    lyrics::{LyricAnalysis, LyricIssue, LyricState, analyze_bytes, analyze_prefix},
    media::PreferredLyrics,
    music_unit::lyric_suffix,
    sources::FileEventKind,
};

mod candidates;
mod notifications;
#[cfg(test)]
mod tests;

use notifications::WatchQueue;

pub(crate) const COALESCE: Duration = Duration::from_millis(300);
const HEALTH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct WatchEvent {
    pub source_id: String,
    /// Library-root relative. For paired moves this is the destination.
    pub path: String,
    pub from: Option<String>,
    pub kind: FileEventKind,
    pub directory: bool,
    /// Affected audio paths, including paths that have disappeared.
    pub candidates: Vec<String>,
    pub window: EventWindow,
}

#[derive(Clone, Copy, Debug)]
pub struct EventWindow {
    first: Instant,
    pub last: Instant,
    pub first_at: i64,
    pub last_at: i64,
}

impl EventWindow {
    pub fn now() -> Self {
        Self::at(Instant::now(), jiff::Timestamp::now().as_millisecond())
    }

    pub(crate) fn at(instant: Instant, timestamp: i64) -> Self {
        Self {
            first: instant,
            last: instant,
            first_at: timestamp,
            last_at: timestamp,
        }
    }

    pub fn merge(&mut self, other: Self) {
        if other.first < self.first {
            self.first = other.first;
            self.first_at = other.first_at;
        }
        if other.last >= self.last {
            self.last = other.last;
            self.last_at = other.last_at;
        }
    }
}

pub struct Monitor {
    shared: Arc<Shared>,
}

pub struct MonitorEvents {
    shared: Arc<Shared>,
    health_at: Instant,
    flush_at: Option<Instant>,
    // Keep the task in self so cancelling recv in select does not lose its batch.
    work: Option<JoinHandle<Vec<SourceChanges>>>,
}

#[derive(Default)]
struct Shared {
    sources: Mutex<HashMap<String, Arc<Registration>>>,
    wake: Arc<Notify>,
    closed: AtomicBool,
}

struct Registration {
    source_id: String,
    root: PathBuf,
    directory: String,
    native: Mutex<Result<Native, String>>,
}

struct Native {
    _watcher: RecommendedWatcher,
    ancestors: Vec<DirectoryId>,
    queue: Arc<WatchQueue>,
}

struct SourceChanges {
    source: Arc<Registration>,
    events: Vec<WatchEvent>,
}

impl Monitor {
    pub fn new() -> Result<(Self, MonitorEvents)> {
        let shared = Arc::new(Shared::default());
        Ok((
            Self {
                shared: shared.clone(),
            },
            MonitorEvents {
                shared,
                health_at: Instant::now() + HEALTH_INTERVAL,
                flush_at: None,
                work: None,
            },
        ))
    }

    /// Install a watch. An unavailable directory stays registered and is retried
    /// while the event receiver is running.
    pub fn register(&mut self, source_id: &str, root: &Path, directory: &str) -> Result<()> {
        ensure!(root.is_absolute(), "music root must be absolute");
        ensure!(
            directory.is_empty() || valid_relative(directory),
            "invalid relative music directory"
        );
        if self
            .shared
            .sources
            .lock()
            .unwrap()
            .get(source_id)
            .is_some_and(|source| source.root == root && source.directory == directory)
        {
            return Ok(());
        }
        let native = Native::attach(root, directory, &self.shared.wake);
        let source = Arc::new(Registration {
            source_id: source_id.into(),
            root: root.to_owned(),
            directory: directory.into(),
            native: Mutex::new(native),
        });
        let previous = self
            .shared
            .sources
            .lock()
            .unwrap()
            .insert(source_id.into(), source);
        drop(previous);
        self.shared.wake.notify_one();
        Ok(())
    }

    pub fn unregister(&mut self, id: &str) {
        let removed = self.shared.sources.lock().unwrap().remove(id);
        drop(removed);
    }

    pub fn failure(&self, id: &str) -> Option<String> {
        let source = self.shared.sources.lock().unwrap().get(id)?.clone();
        match &*source.native.lock().unwrap() {
            Ok(native) => native.queue.failure(),
            Err(message) => Some(message.clone()),
        }
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        let removed = std::mem::take(&mut *self.shared.sources.lock().unwrap());
        drop(removed);
        self.shared.wake.notify_one();
    }
}

impl MonitorEvents {
    /// Return one bounded coalesced batch. Safe to cancel in a Tokio select.
    pub async fn recv(&mut self) -> Option<Vec<WatchEvent>> {
        loop {
            if self.shared.closed.load(Ordering::Acquire) {
                return None;
            }
            if let Some(work) = &mut self.work {
                let changes = work.await.expect("monitor worker panicked");
                self.work = None;
                let sources = self.shared.sources.lock().unwrap();
                let events: Vec<_> = changes
                    .into_iter()
                    .filter(|batch| {
                        sources
                            .get(&batch.source.source_id)
                            .is_some_and(|source| Arc::ptr_eq(source, &batch.source))
                    })
                    .flat_map(|batch| batch.events)
                    .collect();
                if !events.is_empty() {
                    return Some(events);
                }
                continue;
            }

            let now = Instant::now();
            let health = now >= self.health_at;
            let flush = self.flush_at.is_some_and(|deadline| now >= deadline);
            if health || flush {
                if health {
                    self.health_at = now + HEALTH_INTERVAL;
                }
                if flush {
                    self.flush_at = None;
                }
                let sources: Vec<_> = self
                    .shared
                    .sources
                    .lock()
                    .unwrap()
                    .values()
                    .cloned()
                    .collect();
                let wake = self.shared.wake.clone();
                self.work = Some(tokio::task::spawn_blocking(move || {
                    sources
                        .into_iter()
                        .filter_map(|source| {
                            let events = source.poll(&wake, health, flush);
                            (!events.is_empty()).then_some(SourceChanges { source, events })
                        })
                        .collect()
                }));
                continue;
            }

            let deadline = self.health_at.min(self.flush_at.unwrap_or(self.health_at));
            if timeout_at(deadline, self.shared.wake.notified())
                .await
                .is_ok()
                && self.flush_at.is_none()
            {
                // A split rename may already have spent most of its coalescing
                // interval in the queue when another source triggered a flush.
                self.flush_at = self
                    .shared
                    .sources
                    .lock()
                    .unwrap()
                    .values()
                    .filter_map(|source| {
                        source
                            .native
                            .lock()
                            .unwrap()
                            .as_ref()
                            .ok()?
                            .queue
                            .flush_at()
                    })
                    .min();
            }
        }
    }
}

impl Registration {
    // Called on the single blocking worker owned by MonitorEvents. Keep the
    // registration lock out of watch installation and filesystem inspection.
    fn poll(&self, wake: &Arc<Notify>, health: bool, flush: bool) -> Vec<WatchEvent> {
        let current = self
            .native
            .lock()
            .unwrap()
            .as_ref()
            .ok()
            .map(|native| (native.queue.clone(), native.ancestors.clone()));
        if let Some((queue, ancestors)) = current {
            if queue.failure().is_none() {
                if !health && queue.flush_at().is_none() {
                    return Vec::new();
                }
                match open_directory(&self.root, &self.directory) {
                    Ok(opened) if opened.ancestors == ancestors => {
                        if flush {
                            return queue.collect(&self.source_id, wake);
                        }
                        return Vec::new();
                    }
                    Ok(_) => queue.fail("watch directory replaced".into()),
                    Err(error) => queue.fail(format!("watch directory unavailable: {error:#}")),
                }
            }
            if !queue.ready_to_retry() {
                return Vec::new();
            }
            // Release the failed watch before retrying. Inotify can be at
            // the per-user watch limit precisely because this watch failed.
            let message = queue.failure().expect("failed watch is ready to retry");
            let previous = std::mem::replace(&mut *self.native.lock().unwrap(), Err(message));
            drop(previous);
        }
        if health {
            let replacement = Native::attach(&self.root, &self.directory, wake);
            let previous = std::mem::replace(&mut *self.native.lock().unwrap(), replacement);
            drop(previous);
        }
        Vec::new()
    }
}

impl Native {
    fn attach(root: &Path, directory: &str, wake: &Arc<Notify>) -> Result<Self, String> {
        Self::watch(root, directory, wake)
            .map_err(|error| format!("music watch unavailable: {error:#}"))
    }

    fn watch(root: &Path, directory: &str, wake: &Arc<Notify>) -> Result<Self> {
        let opened = open_directory(root, directory)?;
        // Each attachment owns a fresh callback queue, even on recovery at
        // the same path. A late callback cannot enter a replacement watch.
        let queue = Arc::new(WatchQueue::new(root, directory));
        let callback_queue = queue.clone();
        let event_wake = wake.clone();
        let mut watcher = RecommendedWatcher::new(
            move |event| callback_queue.on_event(event, &event_wake),
            Config::default().with_follow_symlinks(false),
        )?;
        watcher.watch(&root.join(directory), RecursiveMode::Recursive)?;
        ensure!(
            opened.ancestors == open_directory(root, directory)?.ancestors,
            "watch directory changed during registration"
        );
        Ok(Self {
            _watcher: watcher,
            ancestors: opened.ancestors,
            queue,
        })
    }
}

fn valid_relative(path: &str) -> bool {
    path.split('/')
        .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\\', '\0']))
}

pub(crate) fn is_staging_path(path: &str) -> bool {
    path.split('/').any(|component| {
        (component.starts_with(".musicdrawer-") && component.ends_with(".tmp"))
            || [
                ".musicdrawer-link-",
                ".musicdrawer-delete-",
                ".musicdrawer-copy-",
            ]
            .iter()
            .any(|prefix| {
                component
                    .strip_prefix(prefix)
                    .is_some_and(|token| uuid::Uuid::parse_str(token).is_ok())
            })
    })
}

fn missing(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<Errno>(),
        Some(&Errno::NOENT | &Errno::NOTDIR | &Errno::LOOP)
    )
}

fn stat_entry(parent: &PinnedDirectory, name: &str) -> Result<Option<Stat>> {
    match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(entry) => Ok(Some(entry)),
        Err(Errno::NOENT | Errno::NAMETOOLONG) => Ok(None),
        Err(error) => Err(error).with_context(|| format!("inspect {name:?}")),
    }
}

/// Return a path-independent file version and the same audio identity that
/// contributed to it. Run on a blocking worker.
pub fn fingerprint(root: &Path, path: &str) -> Result<(String, FileIdentity)> {
    let (version, audio, _) = fingerprint_with_lyrics(root, path)?;
    Ok((version, audio))
}

pub(super) fn fingerprint_with_lyrics(
    root: &Path,
    path: &str,
) -> Result<(String, FileIdentity, Option<PreferredLyrics>)> {
    ensure!(is_music(Path::new(path)), "unsupported music extension");
    let (parent, name) = open_parent(root, path)?;
    let audio = audio_identity(&parent, name)?;
    let observation = observe_lyrics(&parent, name, |_, _| {})?;
    let (current_parent, _) = open_parent(root, path)?;
    ensure!(
        current_parent.ancestors == parent.ancestors && audio_identity(&parent, name)? == audio,
        ReadChanged
    );
    let mut hash = blake3::Hasher::new();
    hash.update(b"musicdrawer-file-version-v1\0");
    hash.update(&serde_json::to_vec(&audio)?);
    for (identity, contents) in observation.versions {
        hash.update(&identity);
        hash.update(contents.as_bytes());
    }
    Ok((
        hash.finalize().to_hex().to_string(),
        audio,
        observation.paired,
    ))
}

pub(super) fn paired_lyrics(
    parent: &PinnedDirectory,
    audio: &str,
) -> Result<Option<PreferredLyrics>> {
    Ok(observe_lyrics(parent, audio, |_, _| {})?.paired)
}

pub(super) fn comparison_lyrics(
    parent: &PinnedDirectory,
    audio: &str,
    valid: &mut Vec<(u64, LyricAnalysis)>,
) -> Result<Option<PreferredLyrics>> {
    Ok(observe_lyrics(parent, audio, |size, analysis| valid.push((size, analysis)))?.paired)
}

struct LyricObservation {
    versions: Vec<(Vec<u8>, blake3::Hash)>,
    paired: Option<PreferredLyrics>,
}

fn observe_lyrics(
    parent: &PinnedDirectory,
    audio: &str,
    mut on_valid: impl FnMut(u64, LyricAnalysis),
) -> Result<LyricObservation> {
    // Hash the complete files for input validation, but cap the amount of text
    // retained for parsing. An incomplete read cannot establish an empty lyric.
    const TEXT_LIMIT: u64 = 1024 * 1024;
    let entries = lyric_identities(parent, audio)?;
    let mut versions = Vec::with_capacity(entries.len());
    let mut display = blake3::Hasher::new();
    let mut size = 0;
    let mut issue = None;
    for (name, identity, change) in &entries {
        let file = open_regular_file(parent, name)
            .with_context(|| format!("open paired lyrics {name:?}"))?;
        let reader = activity::guard_for_removal(file).map_err(|error| {
            if error.is::<activity::MoveBusy>() {
                error.context(ScanReadBusy)
            } else {
                error
            }
        })?;
        let file = reader.file();
        ensure!(
            FileIdentity::from_file(file)? == *identity
                && changed(&rustix::fs::fstat(file)?) == *change,
            ReadChanged
        );
        let mut bytes = Vec::with_capacity(identity.size.min(TEXT_LIMIT) as usize);
        file.take(TEXT_LIMIT)
            .read_to_end(&mut bytes)
            .with_context(|| format!("read paired lyrics {name:?}"))?;
        let mut hash = blake3::Hasher::new();
        hash.update(&bytes);
        let remaining = io::copy(&mut file.take(identity.size.saturating_add(1)), &mut hash)?;
        ensure!(
            remaining + bytes.len() as u64 == identity.size
                && FileIdentity::from_file(file)? == *identity
                && changed(&rustix::fs::fstat(file)?) == *change,
            ReadChanged
        );
        let suffix = lyric_suffix(audio, name).context("invalid lyric suffix")?;
        let extension = suffix
            .rsplit('.')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        let analysis = if remaining == 0 {
            analyze_bytes(&bytes, &extension)
        } else {
            analyze_prefix(&bytes, &extension)
        };
        if issue.is_none() && (remaining > 0 || analysis.state == LyricState::Unknown) {
            let cause = if remaining > 0 {
                "only the first MiB could be checked"
            } else {
                match analysis.issue {
                    Some(LyricIssue::AmbiguousEncoding) => "ambiguous text encoding",
                    Some(LyricIssue::Undecodable) => "invalid or unsupported text encoding",
                    Some(LyricIssue::CorruptText) => "damaged lyric text",
                    Some(LyricIssue::Truncated) => "incomplete lyric text",
                    Some(LyricIssue::UnsupportedFormat) => "unsupported lyric format",
                    Some(LyricIssue::MalformedFormat) | None => "invalid lyric or subtitle syntax",
                }
            };
            issue = Some(format!("{name:?}: {cause}"));
        }
        if analysis.state == LyricState::Valid {
            size += identity.size;
            on_valid(identity.size, analysis);
        }
        let mut key = serde_json::to_vec(identity)?;
        // Preserve the existing version for bare LRCs and ordinary moves. A
        // language or format change, even at the same inode, changes the unit.
        if !suffix.eq_ignore_ascii_case(".lrc") {
            key.extend_from_slice(suffix.to_ascii_lowercase().as_bytes());
        }
        let digest = hash.finalize();
        display.update(suffix.as_bytes());
        display.update(&key);
        display.update(digest.as_bytes());
        versions.push((key, digest));
    }
    ensure!(lyric_identities(parent, audio)? == entries, ReadChanged);
    versions.sort_unstable_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.as_bytes().cmp(right.1.as_bytes()))
    });
    let paired = (issue.is_some() || size > 0).then(|| PreferredLyrics {
        lyrics_unknown: issue.is_some(),
        issue,
        digest: display.finalize().to_hex().to_string(),
        size,
    });
    Ok(LyricObservation { versions, paired })
}

pub fn version(root: &Path, path: &str) -> Result<String> {
    fingerprint(root, path).map(|(version, _)| version)
}

fn audio_identity(parent: &PinnedDirectory, name: &str) -> Result<FileIdentity> {
    stat_entry(parent, name)?
        .as_ref()
        .and_then(FileIdentity::of)
        .context(ReadChanged)
}

#[allow(clippy::unnecessary_cast)] // Stat field widths differ on 32-bit targets.
fn changed(stat: &Stat) -> (i64, i64) {
    (stat.st_ctime as i64, stat.st_ctime_nsec as i64)
}

type LyricEntry = (String, FileIdentity, (i64, i64));

fn lyric_identities(parent: &PinnedDirectory, audio: &str) -> Result<Vec<LyricEntry>> {
    let mut identities = Vec::new();
    for name in lyrics::observed_names(parent, audio)? {
        let entry = stat_entry(parent, &name)?.context(ReadChanged)?;
        if let Some(identity) = FileIdentity::of(&entry) {
            identities.push((name, identity, changed(&entry)));
        }
    }
    Ok(identities)
}

#[cfg(test)]
mod fingerprint_tests {
    use std::{fs, os::unix::fs::symlink};

    use tempfile::tempdir;

    use super::*;

    #[test]
    fn language_sidecars_follow_actual_owners_and_respect_external_locks() -> Result<()> {
        use rustix::fs::{FlockOperation, flock};
        let temp = tempdir()?;
        let root = temp.path().canonicalize()?;
        fs::write(root.join("song.wav"), b"one")?;
        fs::write(root.join("song.mp3"), b"two")?;
        let before = version(&root, "song.wav")?;
        let dir = open_directory(&root, "")?;
        let routing = || lyrics::owners(&dir, "song.en.lrc");
        fs::write(root.join("song.en.lrc"), b"words")?;
        assert_eq!(routing()?, ["song.mp3", "song.wav"]);
        let with_lyrics = version(&root, "song.wav")?;
        assert_ne!(before, with_lyrics);
        let file = fs::File::open(root.join("song.en.lrc"))?;
        flock(&file, FlockOperation::NonBlockingLockExclusive)?;
        assert!(version(&root, "song.wav").unwrap_err().is::<ScanReadBusy>());
        flock(&file, FlockOperation::Unlock)?;
        fs::create_dir(root.join("song.en.wav"))?;
        assert_eq!(with_lyrics, version(&root, "song.wav")?);
        fs::write(root.join("song.en.flac"), b"three")?;
        let mut displaced = lyrics::displaced_owners(&dir, "song.en.flac")?;
        displaced.sort();
        assert_eq!(displaced, ["song.mp3", "song.wav"]);
        assert_eq!(routing()?, ["song.en.flac"]);
        assert_eq!(before, version(&root, "song.wav")?);
        assert_eq!(paired_lyrics(&dir, "song.en.flac")?.unwrap().size, 5);
        fs::remove_file(root.join("song.en.flac"))?;
        assert_eq!(lyrics::displaced_owners(&dir, "song.en.flac")?.len(), 2);
        assert_eq!(with_lyrics, version(&root, "song.wav")?);
        fs::rename(root.join("song.en.lrc"), root.join("song.zh.lrc"))?;
        assert_ne!(with_lyrics, version(&root, "song.wav")?);
        Ok(())
    }

    #[test]
    fn fingerprints_audio_and_paired_lyrics_without_following_symlinks() -> Result<()> {
        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        fs::write(root.join("track.mp3"), b"audio")?;
        let (original, audio) = fingerprint(&root, "track.mp3")?;
        assert_eq!(
            audio,
            super::super::filesystem::identity(&root, "track.mp3")?
        );

        fs::write(root.join("unrelated.lrc"), "not paired")?;
        symlink("unrelated.lrc", root.join("track.lrc"))?;
        assert_eq!(version(&root, "track.mp3")?, original);
        fs::remove_file(root.join("track.lrc"))?;
        fs::write(root.join("track.LrC"), "first line")?;
        let (with_lyrics, same_audio) = fingerprint(&root, "track.mp3")?;
        assert_ne!(original, with_lyrics);
        assert_eq!(same_audio, audio);
        let lyrics = fs::OpenOptions::new()
            .write(true)
            .open(root.join("track.LrC"))?;
        let modified = lyrics.metadata()?.modified()?;
        std::io::Write::write_all(&mut &lyrics, b"other line")?;
        lyrics.set_times(fs::FileTimes::new().set_modified(modified))?;
        let edited = version(&root, "track.mp3")?;
        assert_ne!(with_lyrics, edited);
        let other_spelling = root.join("track.lRc");
        if !other_spelling.try_exists()? {
            fs::write(&other_spelling, "another version")?;
            assert_ne!(version(&root, "track.mp3")?, edited);
            fs::remove_file(other_spelling)?;
            assert_eq!(version(&root, "track.mp3")?, edited);
        }
        fs::create_dir(root.join("archive"))?;
        fs::rename(root.join("track.mp3"), root.join("archive/renamed.mp3"))?;
        fs::rename(root.join("track.LrC"), root.join("archive/renamed.lrc"))?;
        assert_eq!(
            fingerprint(&root, "archive/renamed.mp3")?,
            (edited, audio.clone())
        );

        symlink("archive", root.join("link"))?;
        symlink("archive/renamed.mp3", root.join("link.mp3"))?;
        assert!(version(&root, "link/renamed.mp3").is_err());
        assert!(version(&root, "link.mp3").is_err());
        fs::write(root.join("replacement.mp3"), b"audio")?;
        fs::rename(
            root.join("replacement.mp3"),
            root.join("archive/renamed.mp3"),
        )?;
        assert_ne!(fingerprint(&root, "archive/renamed.mp3")?.1, audio);
        Ok(())
    }
}
