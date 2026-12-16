use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::Result;
use notify::event::{
    AccessKind, AccessMode, CreateKind, MetadataKind, ModifyKind, RemoveKind, RenameMode,
};
use notify::{Event, EventKind};
use rustix::fs::FileType;
use tokio::sync::Notify;
use tokio::time::Instant;

use super::{
    COALESCE, EventWindow, FileEventKind, HEALTH_INTERVAL, WatchEvent, candidates, is_staging_path,
    valid_relative,
};

pub(super) const MAX_CHANGES: usize = 4096;

pub(super) struct WatchQueue {
    root: PathBuf,
    selected: PathBuf,
    #[cfg(target_os = "macos")]
    registration: (Instant, jiff::Timestamp),
    #[cfg(target_os = "macos")]
    recent: Mutex<std::collections::HashMap<String, Observed>>,
    pending: Mutex<Pending>,
}

#[cfg(target_os = "macos")]
#[derive(PartialEq)]
struct Observed {
    device: i32,
    inode: u64,
    birth: (i64, i64),
}

#[derive(Default)]
struct Pending {
    changes: Vec<Change>,
    failure: Option<(Instant, String)>,
}

struct Change {
    path: String,
    from: Option<String>,
    kind: FileEventKind,
    directory: bool,
    rename: Option<(RenameMode, Option<usize>)>,
    window: EventWindow,
}

impl WatchQueue {
    pub(super) fn new(root: &Path, directory: &str) -> Self {
        Self {
            root: root.into(),
            selected: root.join(directory),
            #[cfg(target_os = "macos")]
            registration: (Instant::now(), jiff::Timestamp::now()),
            #[cfg(target_os = "macos")]
            recent: Mutex::default(),
            pending: Mutex::default(),
        }
    }

    pub(super) fn failure(&self) -> Option<String> {
        self.pending
            .lock()
            .unwrap()
            .failure
            .as_ref()
            .map(|(_, message)| message.clone())
    }

    pub(super) fn fail(&self, message: String) {
        self.pending.lock().unwrap().fail(message);
    }

    pub(super) fn ready_to_retry(&self) -> bool {
        self.pending
            .lock()
            .unwrap()
            .failure
            .as_ref()
            .is_some_and(|(since, _)| since.elapsed() >= HEALTH_INTERVAL)
    }

    pub(super) fn flush_at(&self) -> Option<Instant> {
        self.pending
            .lock()
            .unwrap()
            .changes
            .first()
            .map(|change| change.window.first + COALESCE)
    }

    pub(super) fn on_event(&self, event: notify::Result<Event>, wake: &Notify) {
        let event = match event {
            Ok(event) => event,
            Err(error) => return self.fail(format!("file notification error: {error}")),
        };
        if event.need_rescan() {
            return self.fail("native file notification overflow; events lost".into());
        }
        let renamed = matches!(event.kind, EventKind::Modify(ModifyKind::Name(_)));
        if event.info() == Some("root changed")
            || (event.paths.contains(&self.selected)
                && (matches!(event.kind, EventKind::Remove(_))
                    || (renamed && !cfg!(target_os = "macos"))))
        {
            return self.fail("watch directory removed or renamed".into());
        }
        let kind = match event.kind {
            EventKind::Create(_) => FileEventKind::Created,
            EventKind::Remove(_) => FileEventKind::Deleted,
            EventKind::Modify(ModifyKind::Name(_)) => FileEventKind::Moved,
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) => return,
            EventKind::Modify(_) | EventKind::Access(AccessKind::Close(AccessMode::Write)) => {
                FileEventKind::Modified
            }
            _ => return,
        };
        let directory = matches!(
            event.kind,
            EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
        );
        let mut pending = self.pending.lock().unwrap();
        if pending.failure.is_some() {
            return;
        }
        let window = EventWindow::now();
        let mut paths = event.paths.iter().filter_map(|path| self.relative(path));
        if let EventKind::Modify(ModifyKind::Name(mode)) = event.kind {
            let Some(first) = paths.next() else { return };
            let (from, path, mode) = match paths.next_back() {
                Some(last) => (Some(first.to_owned()), last, RenameMode::Both),
                None => (None, first, mode),
            };
            pending.push(Change {
                path: path.into(),
                from,
                kind,
                directory,
                rename: Some((mode, event.tracker())),
                window,
            });
        } else {
            for path in paths {
                pending.push(Change {
                    path: path.into(),
                    from: None,
                    kind,
                    directory,
                    rename: None,
                    window,
                });
            }
        }
        if !pending.changes.is_empty() {
            wake.notify_one();
        }
    }

    fn relative<'a>(&self, path: &'a Path) -> Option<&'a str> {
        if path == self.selected || !path.starts_with(&self.selected) {
            return None;
        }
        let relative = path.strip_prefix(&self.root).ok()?.to_str()?;
        (valid_relative(relative) && !is_staging_path(relative)).then_some(relative)
    }

    pub(super) fn collect(&self, source_id: &str, wake: &Notify) -> Vec<WatchEvent> {
        let mut pending = self.pending.lock().unwrap();
        // A callback can be in between the two sides when a previous change's
        // flush timer fires. Keep the unfinished tail for the next wakeup.
        let mut end = pending
            .changes
            .iter()
            .position(|change| {
                matches!(
                    change.rename,
                    Some((RenameMode::From | RenameMode::To | RenameMode::Any, _))
                ) && change.window.first.elapsed() < COALESCE
            })
            .unwrap_or(pending.changes.len());
        // Two adjacent FSEvents endpoints can straddle the cutoff by a few
        // microseconds. Resolve them in the same batch.
        if end > 0
            && pending.changes[end - 1].rename == Some((RenameMode::Any, None))
            && pending
                .changes
                .get(end)
                .is_some_and(|next| next.rename == Some((RenameMode::Any, None)))
        {
            end += 1;
        }
        let changes = pending.changes.drain(..end).collect::<Vec<_>>();
        if !pending.changes.is_empty() {
            wake.notify_one();
        }
        drop(pending);
        match self.resolve(source_id, changes) {
            Ok(events) if self.failure().is_none() => events,
            Ok(_) => Vec::new(),
            Err(error) => {
                self.fail(format!("resolve file notification: {error:#}"));
                Vec::new()
            }
        }
    }

    fn resolve(&self, source_id: &str, changes: Vec<Change>) -> Result<Vec<WatchEvent>> {
        let mut events = Vec::new();
        let mut changes = changes.into_iter().peekable();
        while let Some(mut change) = changes.next() {
            let mut entry = candidates::inspect(&self.root, &change.path)?;
            #[cfg(target_os = "macos")]
            if change.kind == FileEventKind::Created
                && changes.peek().is_some_and(|next| {
                    next.path == change.path && next.kind == FileEventKind::Deleted
                })
                && ((entry.is_none() && change.window.first == change.window.last)
                    || self.recent.lock().unwrap().contains_key(&change.path))
            {
                // A removal can retain the create flag even for a file that
                // predates registration and has no entry in `recent`.
                let removal = changes.next().unwrap();
                change.kind = FileEventKind::Deleted;
                change.window.merge(removal.window);
            }
            // FSEvents sends consecutive, untracked rename notifications in
            // old/new order. A move across the watch boundary has just one.
            if change.rename == Some((RenameMode::Any, None))
                && entry.is_none()
                && let Some(next) = changes.peek()
                && next.rename == Some((RenameMode::Any, None))
                && let Some(target) = candidates::inspect(&self.root, &next.path)?
            {
                let next = changes.next().unwrap();
                change.from = Some(std::mem::replace(&mut change.path, next.path));
                change.window.merge(next.window);
                entry = Some(target);
            }
            #[cfg(target_os = "macos")]
            if !self.classify(&mut change, entry.as_ref()) {
                continue;
            }
            change.directory |= entry
                .as_ref()
                .is_some_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::Directory);
            let mut event = WatchEvent {
                source_id: source_id.into(),
                path: change.path,
                from: change.from,
                kind: change.kind,
                directory: change.directory,
                candidates: Vec::new(),
                window: change.window,
            };
            if !event.directory {
                event.candidates = candidates::associated(&self.root, &self.selected, &event)?;
            }
            events.push(event);
        }
        Ok(events)
    }

    #[cfg(target_os = "macos")]
    fn classify(&self, change: &mut Change, entry: Option<&rustix::fs::Stat>) -> bool {
        // FSEvents can repeat the creation flag on subsequent writes to the
        // same file. Follow only identities learned from this registration.
        let mut recent = self.recent.lock().unwrap();
        if let Some(from) = &change.from {
            recent.remove(from);
        }
        let previous = recent.remove(&change.path);
        if let Some(stat) = entry {
            if change.kind == FileEventKind::Created
                && self.created_before_registration(stat, change.window)
            {
                return false;
            }
            let identity = Observed {
                device: stat.st_dev,
                inode: stat.st_ino,
                birth: (stat.st_birthtime, stat.st_birthtime_nsec),
            };
            let (_, wall) = self.registration;
            let created_before_watch = identity.birth.1 != 0
                && identity.birth < (wall.as_second(), i64::from(wall.subsec_nanosecond()));
            if (change.kind == FileEventKind::Created && created_before_watch)
                || (change.from.is_none()
                    && previous.as_ref() == Some(&identity)
                    && (change.kind == FileEventKind::Created
                        || change.rename == Some((RenameMode::Any, None))))
            {
                change.kind = FileEventKind::Modified;
            }
            if recent.len() >= MAX_CHANGES {
                recent.clear();
            }
            recent.insert(change.path.clone(), identity);
        }
        true
    }

    #[cfg(target_os = "macos")]
    fn created_before_registration(&self, stat: &rustix::fs::Stat, window: EventWindow) -> bool {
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
    fn fail(&mut self, message: String) {
        if self.failure.is_none() {
            tracing::warn!(%message, "file notification stream interrupted");
            self.changes.clear();
            self.failure = Some((Instant::now(), message));
        }
    }

    fn push(&mut self, mut change: Change) {
        if self.failure.is_some() {
            return;
        }
        // inotify may emit From, To and Both for the same cookie. Interleaved
        // pairs may only get the two halves, so combine them here as well.
        if let Some((mode, Some(cookie))) = change.rename
            && let Some(previous) = self
                .changes
                .iter_mut()
                .rev()
                .find(|entry| entry.rename.is_some_and(|(_, id)| id == Some(cookie)))
        {
            previous.window.merge(change.window);
            if mode == RenameMode::Both {
                previous.from = change.from;
                previous.path = change.path;
            } else if previous.rename == Some((RenameMode::From, Some(cookie)))
                && mode == RenameMode::To
            {
                previous.from = Some(std::mem::replace(&mut previous.path, change.path));
            } else {
                return;
            }
            previous.rename = Some((RenameMode::Both, Some(cookie)));
            return;
        }
        if let Some(previous) =
            self.changes.iter_mut().rev().find(|entry| {
                entry.path == change.path || entry.from.as_ref() == Some(&change.path)
            })
            && previous.path == change.path
        {
            if (previous.kind == change.kind
                && previous.rename == change.rename
                && previous.from == change.from)
                || change.kind == FileEventKind::Modified
                // FSEvents can retain rename flags on an explicit removal.
                || (previous.kind == FileEventKind::Deleted
                    && change.rename == Some((RenameMode::Any, None)))
            {
                previous.window.merge(change.window);
                previous.directory |= change.directory;
                return;
            }
            if change.rename == Some((RenameMode::Any, None))
                && previous.kind == FileEventKind::Created
            {
                change.window.merge(previous.window);
                change.directory |= previous.directory;
                *previous = change;
                return;
            }
        }
        if self.changes.len() == MAX_CHANGES {
            self.fail("file notification queue overflow; events lost".into());
        } else {
            self.changes.push(change);
        }
    }
}
