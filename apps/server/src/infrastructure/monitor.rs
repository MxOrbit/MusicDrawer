use std::collections::{BTreeMap, HashMap};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use notify::event::{AccessKind, AccessMode, CreateKind, MetadataKind, ModifyKind, RemoveKind};
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use rustix::fs::{AtFlags, FileType, Stat, statat};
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
    music_unit::{is_lyric, lyric_suffix},
};

const MAX_PATHS: usize = 256;
const COALESCE: Duration = Duration::from_millis(300);
const HEALTH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct WatchEvent {
    pub source_id: String,
    /// The event path. None asks for a rescan of the source.
    pub path: Option<String>,
    /// Scan hints relative to the library root. The flag counts an audio path
    /// in the queue summary. Directory hints are still needed for coverage.
    pub candidates: Vec<(String, bool)>,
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
    directory: String,
    queue: Arc<WatchQueue>,
    native: Mutex<Native>,
}

struct WatchQueue {
    root: PathBuf,
    selected: PathBuf,
    #[cfg(target_os = "macos")]
    registration: (Instant, jiff::Timestamp),
    pending: Mutex<Pending>,
    invalidated: AtomicBool,
}

#[derive(Default)]
struct Pending {
    rescan: Option<EventWindow>,
    paths: BTreeMap<String, PendingPath>,
}

struct PendingPath {
    may_be_directory: bool,
    #[cfg(target_os = "macos")]
    file_created: bool,
    window: EventWindow,
}

#[derive(Default)]
struct Native {
    watcher: Option<(RecommendedWatcher, Vec<DirectoryId>)>,
    recovering: bool,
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
        let mut sources = self.shared.sources.lock().unwrap();
        if sources
            .get(source_id)
            .is_some_and(|source| source.queue.root == root && source.directory == directory)
        {
            return Ok(());
        }
        let source = Arc::new(Registration {
            source_id: source_id.into(),
            directory: directory.into(),
            queue: Arc::new(WatchQueue {
                root: root.to_owned(),
                selected: root.join(directory),
                #[cfg(target_os = "macos")]
                registration: (Instant::now(), jiff::Timestamp::now()),
                pending: Mutex::default(),
                invalidated: AtomicBool::new(false),
            }),
            native: Mutex::default(),
        });
        let previous = sources.insert(source_id.into(), source.clone());
        drop(sources);
        drop(previous);
        source.refresh(&self.shared.wake);
        self.shared.wake.notify_one();
        Ok(())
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
    /// An observed event may still be queued in the callback or resolving scan hints.
    pub fn has_buffered_events(&self) -> bool {
        self.work.is_some()
            || self.shared.sources.lock().unwrap().values().any(|source| {
                let pending = source.queue.pending.lock().unwrap();
                pending.rescan.is_some() || !pending.paths.is_empty()
            })
    }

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
                            let repair = source.queue.invalidated.load(Ordering::Acquire);
                            if health || repair {
                                source.refresh(&wake);
                            }
                            let events = if flush || repair {
                                source.queue.collect(&source.source_id)
                            } else {
                                Vec::new()
                            };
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
            {
                self.flush_at
                    .get_or_insert_with(|| Instant::now() + COALESCE);
            }
        }
    }
}

impl Registration {
    fn refresh(&self, wake: &Arc<Notify>) {
        let mut native = self.native.lock().unwrap();
        let queue = &self.queue;
        let invalidated = queue.invalidated.swap(false, Ordering::AcqRel);
        let opened = open_directory(&queue.root, &self.directory);
        if !invalidated
            && let (Some((_, identity)), Ok(opened)) = (&native.watcher, &opened)
            && *identity == opened.ancestors
        {
            return;
        }

        let had_watch = native.watcher.take().is_some();
        let result = opened.and_then(|opened| {
            let callback_queue = queue.clone();
            let event_wake = wake.clone();
            let mut watcher = RecommendedWatcher::new(
                move |event| callback_queue.on_event(event, &event_wake),
                Config::default().with_follow_symlinks(false),
            )?;
            watcher.watch(&queue.selected, RecursiveMode::Recursive)?;
            ensure!(
                opened.ancestors == open_directory(&queue.root, &self.directory)?.ancestors,
                "watch directory changed during registration"
            );
            Ok((watcher, opened.ancestors))
        });
        match result {
            Ok(watcher) => {
                native.watcher = Some(watcher);
                if had_watch || native.recovering || invalidated {
                    queue.pending.lock().unwrap().rescan(EventWindow::now());
                    wake.notify_one();
                }
                native.recovering = false;
            }
            Err(error) => {
                if !native.recovering {
                    tracing::warn!(source_id = %self.source_id, %error, "music watch unavailable");
                }
                native.recovering = true;
                if had_watch {
                    queue.pending.lock().unwrap().rescan(EventWindow::now());
                    wake.notify_one();
                }
            }
        }
    }
}

impl WatchQueue {
    fn on_event(&self, event: notify::Result<Event>, wake: &Notify) {
        let Ok(event) = event else {
            self.invalidate(wake);
            return;
        };
        if event.need_rescan() || event.info() == Some("root changed") {
            self.invalidate(wake);
            return;
        }
        if matches!(event.kind, EventKind::Access(kind) if kind != AccessKind::Close(AccessMode::Write))
            || event.kind == EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))
        {
            return;
        }
        let may_be_directory = matches!(
            event.kind,
            EventKind::Create(CreateKind::Any | CreateKind::Folder | CreateKind::Other)
                | EventKind::Remove(RemoveKind::Any | RemoveKind::Folder | RemoveKind::Other)
                | EventKind::Modify(ModifyKind::Name(_))
                | EventKind::Any
                | EventKind::Other
        );
        #[cfg(target_os = "macos")]
        let file_created = event.kind == EventKind::Create(CreateKind::File);
        if matches!(
            event.kind,
            EventKind::Remove(_) | EventKind::Modify(ModifyKind::Name(_))
        ) && event.paths.iter().any(|path| path == &self.selected)
        {
            self.invalidate(wake);
            return;
        }
        let mut pending = self.pending.lock().unwrap();
        let window = EventWindow::now();
        for path in event.paths {
            let Some(relative) = self.relative(&path) else {
                continue;
            };
            if let Some(rescan) = pending.rescan.as_mut() {
                rescan.merge(window);
            } else {
                pending
                    .paths
                    .entry(relative.into())
                    .and_modify(|change| {
                        change.may_be_directory |= may_be_directory;
                        #[cfg(target_os = "macos")]
                        {
                            change.file_created |= file_created;
                        }
                        change.window.merge(window);
                    })
                    .or_insert(PendingPath {
                        may_be_directory,
                        #[cfg(target_os = "macos")]
                        file_created,
                        window,
                    });
            }
            if pending.paths.len() > MAX_PATHS {
                pending.rescan(window);
            }
        }
        if pending.rescan.is_some() || !pending.paths.is_empty() {
            wake.notify_one();
        }
    }

    fn invalidate(&self, wake: &Notify) {
        self.invalidated.store(true, Ordering::Release);
        self.pending.lock().unwrap().rescan(EventWindow::now());
        wake.notify_one();
    }

    fn relative<'a>(&self, path: &'a Path) -> Option<&'a str> {
        if path
            .strip_prefix(&self.selected)
            .ok()?
            .as_os_str()
            .is_empty()
        {
            return None;
        }
        let relative = path.strip_prefix(&self.root).ok()?.to_str()?;
        (valid_relative(relative) && !is_staging_path(relative)).then_some(relative)
    }

    fn collect(&self, source_id: &str) -> Vec<WatchEvent> {
        let mut pending = std::mem::take(&mut *self.pending.lock().unwrap());
        let rescan = |window| WatchEvent {
            source_id: source_id.into(),
            path: None,
            candidates: Vec::new(),
            window,
        };
        if let Some(window) = pending.rescan {
            return vec![rescan(window)];
        }
        let mut events = Vec::new();
        let mut count = 0;
        let mut observed = None::<EventWindow>;
        while let Some((path, change)) = pending.paths.pop_first() {
            let mut paths = BTreeMap::new();
            let collected = self.collect_path(&path, &change, &mut paths);
            if matches!(collected, Ok(false)) {
                continue;
            }
            let window = observed.get_or_insert(change.window);
            window.merge(change.window);
            if collected.is_err() || count + paths.len() > MAX_PATHS {
                pending.rescan(*window);
                return vec![rescan(pending.rescan.unwrap())];
            }
            count += paths.len();
            events.push(WatchEvent {
                source_id: source_id.into(),
                path: Some(path),
                candidates: paths.into_iter().map(|(path, dir)| (path, !dir)).collect(),
                window: change.window,
            });
        }
        events
    }

    fn collect_path(
        &self,
        path: &str,
        change: &PendingPath,
        paths: &mut BTreeMap<String, bool>,
    ) -> Result<bool> {
        let may_be_directory = change.may_be_directory;
        let (parent, name) = match open_parent(&self.root, path) {
            Ok(pinned) => pinned,
            Err(error) if missing(&error) => {
                if may_be_directory || is_music(Path::new(path)) {
                    paths.insert(path.into(), !is_music(Path::new(path)));
                }
                return Ok(true);
            }
            Err(error) => return Err(error),
        };
        let entry = stat_entry(&parent, name)?;
        let kind = entry.map(|entry| FileType::from_raw_mode(entry.st_mode));
        #[cfg(target_os = "macos")]
        if change.file_created
            && !may_be_directory
            && kind == Some(FileType::RegularFile)
            && let Some(stat) = entry
            && self.created_before_registration(&stat, change.window)
        {
            return Ok(false);
        }
        let prefix = path.rsplit_once('/').map_or("", |(directory, _)| directory);
        if is_music(Path::new(name)) {
            collect_siblings(
                &parent,
                lyrics::displaced_owners(&parent, name)?,
                prefix,
                paths,
            )?;
        }
        if kind == Some(FileType::Directory) {
            if may_be_directory && open_directory(&self.root, path).is_ok() {
                paths.insert(path.into(), true);
            }
        } else if kind == Some(FileType::RegularFile) && is_music(Path::new(name)) {
            paths.insert(path.into(), false);
        } else if is_lyric(name) {
            collect_siblings(&parent, lyrics::owners(&parent, name)?, prefix, paths)?;
        } else if kind.is_none() && (may_be_directory || is_music(Path::new(name))) {
            paths.insert(path.into(), !is_music(Path::new(name)));
        }
        Ok(true)
    }

    #[cfg(target_os = "macos")]
    fn created_before_registration(&self, stat: &Stat, window: EventWindow) -> bool {
        let (started, wall) = self.registration;
        if window.last > started + HEALTH_INTERVAL || window.first_at < wall.as_millisecond() {
            return false;
        }
        let cutoff = (wall.as_second(), i64::from(wall.subsec_nanosecond()));
        [
            (stat.st_birthtime, stat.st_birthtime_nsec),
            (stat.st_ctime, stat.st_ctime_nsec),
            (stat.st_mtime, stat.st_mtime_nsec),
        ]
        .into_iter()
        .all(|stamp| stamp.1 != 0 && stamp < cutoff)
    }
}

impl Pending {
    fn rescan(&mut self, window: EventWindow) {
        let rescan = self.rescan.get_or_insert(window);
        rescan.merge(window);
        for path in std::mem::take(&mut self.paths).into_values() {
            rescan.merge(path.window);
        }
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

fn collect_siblings(
    parent: &PinnedDirectory,
    candidates: Vec<String>,
    prefix: &str,
    output: &mut BTreeMap<String, bool>,
) -> Result<()> {
    for name in candidates {
        if !valid_relative(&name)
            || !stat_entry(parent, &name)?
                .is_some_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile)
        {
            continue;
        }
        let path = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        output.insert(path, false);
        if output.len() > MAX_PATHS {
            break;
        }
    }
    Ok(())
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
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use notify::event::{DataChange, Flag, RenameMode};
    use tempfile::tempdir;
    use tokio::time::timeout;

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
        let routing = || -> Result<_> {
            let mut output = BTreeMap::new();
            collect_siblings(&dir, lyrics::owners(&dir, "song.en.lrc")?, "", &mut output)?;
            Ok(output.into_keys().collect::<Vec<_>>())
        };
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

    #[test]
    #[cfg(target_os = "macos")]
    fn late_create_suppression_keeps_moves_edits_deletions_and_uncertain_events() -> Result<()> {
        let temp = tempdir()?;
        let root = temp.path().canonicalize()?;
        let selected = root.join("incoming");
        fs::create_dir(&selected)?;
        for name in ["old.wav", "edited.wav", "gone.wav", "other.wav"] {
            fs::write(selected.join(name), "original")?;
        }
        fs::write(root.join("outside.wav"), "import")?;
        let queue = WatchQueue {
            root: root.clone(),
            selected: selected.clone(),
            registration: (Instant::now(), jiff::Timestamp::now()),
            pending: Mutex::default(),
            invalidated: AtomicBool::new(false),
        };
        let wake = Notify::new();
        let send = |name: &str, kind| {
            queue.on_event(Ok(Event::new(kind).add_path(selected.join(name))), &wake);
        };
        let create = EventKind::Create(CreateKind::File);
        let write = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        for name in ["old.wav", "edited.wav", "gone.wav"] {
            send(name, create);
            send(name, write);
        }
        let edited = fs::OpenOptions::new()
            .write(true)
            .open(selected.join("edited.wav"))?;
        let modified = edited.metadata()?.modified()?;
        std::io::Write::write_all(&mut &edited, b"replaced")?;
        edited.set_times(fs::FileTimes::new().set_modified(modified))?;
        fs::remove_file(selected.join("gone.wav"))?;
        send("gone.wav", EventKind::Remove(RemoveKind::File));
        fs::rename(root.join("outside.wav"), selected.join("moved.wav"))?;
        send("moved.wav", create);
        send(
            "moved.wav",
            EventKind::Modify(ModifyKind::Name(RenameMode::To)),
        );
        fs::write(selected.join("fresh.wav"), "new")?;
        send("fresh.wav", create);
        send("other.wav", write);
        let paths: Vec<_> = queue
            .collect("source")
            .into_iter()
            .flat_map(|event| event.candidates.into_iter().map(|(path, _)| path))
            .collect();
        assert_eq!(
            paths,
            [
                "incoming/edited.wav",
                "incoming/fresh.wav",
                "incoming/gone.wav",
                "incoming/moved.wav",
                "incoming/other.wav"
            ]
        );
        let stat = rustix::fs::stat(selected.join("old.wav"))?;
        let (start, wall) = queue.registration;
        assert!(
            !queue.created_before_registration(
                &stat,
                EventWindow::at(start, wall.as_millisecond() - 1)
            )
        );
        assert!(!queue.created_before_registration(
            &stat,
            EventWindow::at(start + HEALTH_INTERVAL * 2, wall.as_millisecond())
        ));
        Ok(())
    }

    #[test]
    fn coalesces_bounded_hints_and_emits_sticky_rescans() -> Result<()> {
        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let queue = WatchQueue {
            root: root.clone(),
            selected: root.clone(),
            #[cfg(target_os = "macos")]
            registration: (Instant::now(), jiff::Timestamp::now()),
            pending: Mutex::default(),
            invalidated: AtomicBool::new(false),
        };
        let wake = Notify::new();
        let on_event = |kind, path: &str| {
            queue.on_event(Ok(Event::new(kind).add_path(root.join(path))), &wake);
        };

        fs::create_dir(root.join("album.mp3"))?;
        fs::write(root.join("album.mp3/track.mp3"), "")?;
        fs::write(root.join("read.mp3"), "")?;
        fs::write(root.join(".musicdrawer-fake.tmp"), "")?;
        symlink("read.mp3", root.join("link.mp3"))?;
        let file_created = EventKind::Create(CreateKind::File);
        let changed = EventKind::Modify(ModifyKind::Data(DataChange::Content));
        on_event(
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            "read.mp3",
        );
        let moved = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        on_event(moved, ".musicdrawer-fake.tmp");
        assert!(queue.pending.lock().unwrap().paths.is_empty());
        on_event(file_created, "link.mp3");
        on_event(changed, "album.mp3/track.mp3");
        on_event(moved, "album.mp3");
        on_event(changed, "album.mp3/track.mp3");
        assert!(
            queue
                .collect("test")
                .iter()
                .any(|event| event.candidates.contains(&("album.mp3".into(), false)))
        );

        for index in 0..=MAX_PATHS {
            on_event(changed, &format!("track-{index}.flac"));
        }
        assert!(queue.pending.lock().unwrap().paths.is_empty());
        on_event(changed, "read.mp3");
        assert!(
            queue
                .collect("test")
                .iter()
                .any(|event| event.path.is_none())
        );
        on_event(changed, "read.mp3");
        assert!(
            queue
                .collect("test")
                .iter()
                .any(|event| event.candidates.contains(&("read.mp3".into(), true)))
        );

        queue.on_event(
            Ok(Event::new(EventKind::Other).set_flag(Flag::Rescan)),
            &wake,
        );
        assert!(queue.invalidated.load(Ordering::Acquire));
        assert!(
            queue
                .collect("test")
                .iter()
                .any(|event| event.path.is_none())
        );
        Ok(())
    }

    #[tokio::test]
    #[cfg_attr(target_os = "macos", ignore = "requires access to macOS FSEvents")]
    async fn native_watch_routes_lyrics_and_recovers_removed_source() -> Result<()> {
        let temp = tempdir()?;
        let root = fs::canonicalize(temp.path())?;
        let selected = root.join("incoming");
        fs::create_dir(&selected)?;
        fs::write(selected.join("track.mp3"), "audio")?;
        let (mut monitor, mut events) = Monitor::new()?;
        monitor.register("test", &root, "incoming")?;

        fs::write(selected.join("track.LrC"), "first line")?;
        receive(&mut events, Some("incoming/track.mp3"))
            .await
            .context("create lyrics")?;
        fs::remove_file(selected.join("track.LrC"))?;
        receive(&mut events, Some("incoming/track.mp3"))
            .await
            .context("remove lyrics")?;

        fs::write(selected.join("track.zh-Hant.VtT"), "WEBVTT\n")?;
        receive(&mut events, Some("incoming/track.mp3"))
            .await
            .context("create language subtitle")?;
        fs::remove_file(selected.join("track.zh-Hant.VtT"))?;
        receive(&mut events, Some("incoming/track.mp3"))
            .await
            .context("remove language subtitle")?;

        let staged = root.join("staged");
        fs::create_dir(&staged)?;
        fs::write(staged.join("import.flac"), "audio")?;
        fs::rename(&staged, selected.join("album"))?;
        receive(&mut events, Some("incoming/album")).await?;

        fs::rename(&selected, root.join("old"))?;
        receive(&mut events, None).await?;
        fs::create_dir(&selected)?;
        fs::write(selected.join("during-gap.mp3"), "audio")?;
        receive(&mut events, None).await?;
        fs::write(selected.join("after-attach.mp3"), "audio")?;
        receive(&mut events, Some("incoming/after-attach.mp3")).await?;

        drop(monitor);
        assert!(events.recv().await.is_none());
        Ok(())
    }

    async fn receive(events: &mut MonitorEvents, path: Option<&str>) -> Result<()> {
        timeout(Duration::from_secs(8), async {
            while let Some(batch) = events.recv().await {
                if batch.iter().any(|event| {
                    event.source_id == "test"
                        && match path {
                            None => event.path.is_none(),
                            Some(path) => {
                                event.candidates.iter().any(|candidate| candidate.0 == path)
                            }
                        }
                }) {
                    return Ok(());
                }
            }
            anyhow::bail!("monitor closed");
        })
        .await
        .with_context(|| format!("waiting for watch path {path:?}"))?
    }
}
