use std::{
    collections::{BTreeMap, BTreeSet, HashMap, hash_map::Entry},
    path::Path,
    time::Duration,
};

use tokio::time::Instant;

use crate::{
    domain::{
        music_unit::is_lyric,
        sources::{
            AutomationPlan, FileCategory, FileEventKind, FileEventRecord, FileScope, FileTrigger,
            Patterns, PlanTrigger, QuietMode, Source, closest_source, contains_path,
        },
    },
    infrastructure::{
        audio::is_music,
        discovery::valid_segment,
        filesystem::{
            attachments,
            release_archive::{extension, image_extension},
        },
        monitor::{EventWindow, WatchEvent, is_staging_path},
    },
};

#[derive(Default)]
pub(super) struct Windows {
    subscriptions: HashMap<Key, Subscription>,
    ignores: HashMap<String, Patterns>,
}

#[derive(Debug)]
pub(super) struct ReadyBatch {
    pub source_id: String,
    pub plan_id: String,
    pub trigger_id: String,
    pub event: FileEventRecord,
    pub paths: Vec<String>,
}

#[derive(PartialEq, Eq, Hash)]
struct Key {
    source: String,
    plan: String,
    trigger: String,
}

struct Subscription {
    enabled_at: Option<Instant>,
    exclude: Patterns,
    groups: Vec<(Patterns, Patterns)>,
    pending: BTreeMap<String, Window>,
}

struct Window {
    kind: FileEventKind,
    path: String,
    from: Option<String>,
    time: EventWindow,
    count: u64,
    paths: BTreeSet<String>,
}

fn active(source: &Source) -> impl Iterator<Item = (&AutomationPlan, &PlanTrigger, &FileTrigger)> {
    source
        .config
        .plans
        .iter()
        .filter(|plan| source.config.enabled && plan.enabled)
        .flat_map(|plan| {
            plan.triggers
                .iter()
                .filter(|trigger| trigger.enabled)
                .filter_map(move |trigger| Some((plan, trigger, trigger.files.as_ref()?)))
        })
}

impl Key {
    fn new(source: &Source, plan: &AutomationPlan, trigger: &PlanTrigger) -> Self {
        Self {
            source: source.id.clone(),
            plan: plan.id.clone(),
            trigger: trigger.id.clone(),
        }
    }
}

impl Windows {
    pub(super) fn is_empty(&self) -> bool {
        self.subscriptions
            .values()
            .all(|entry| entry.pending.is_empty())
    }

    pub(super) fn reconcile(&mut self, before: &[Source], after: &[Source]) {
        self.reconcile_at(before, after, Instant::now());
    }

    fn reconcile_at(&mut self, before: &[Source], after: &[Source], now: Instant) {
        let mut previous = std::mem::take(&mut self.subscriptions);
        self.ignores.clear();
        for source in after {
            let old = before.iter().find(|old| {
                old.id == source.id
                    && old.root_key == source.root_key
                    && old.config.directory == source.config.directory
                    && old.config.ignore == source.config.ignore
                    && old.config.quiet == source.config.quiet
            });
            for (plan, trigger, files) in active(source) {
                let key = Key::new(source, plan, trigger);
                // Revision changes also cover edits to unrelated plans and timers.
                let unchanged = old.is_some_and(|old| {
                    active(old)
                        .any(|(p, t, _)| p.id == plan.id && p.steps == plan.steps && t == trigger)
                });
                if unchanged && let Some(entry) = previous.remove(&key) {
                    self.subscriptions.insert(key, entry);
                } else if let Ok(entry) = Subscription::new(files, (!unchanged).then_some(now)) {
                    self.subscriptions.insert(key, entry);
                }
            }
        }
    }

    pub(super) fn observe(&mut self, sources: &[Source], event: WatchEvent) {
        let Some(source) = sources
            .iter()
            .find(|s| s.id == event.source_id && s.config.enabled)
        else {
            return;
        };
        let ignore = match self.ignores.entry(source.id.clone()) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let Ok(patterns) = Patterns::new(&source.config.ignore) else {
                    return;
                };
                entry.insert(patterns)
            }
        };
        let change = Change::new(sources, source, ignore, &event);
        if change.visible.is_empty() && change.ignored.is_empty() {
            return;
        }
        let mut winner = None;
        for (plan, trigger, files) in active(source) {
            let key = Key::new(source, plan, trigger);
            let subscription = match self.subscriptions.entry(key) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let Ok(subscription) = Subscription::new(files, None) else {
                        continue;
                    };
                    entry.insert(subscription)
                }
            };
            if subscription
                .enabled_at
                .is_some_and(|at| event.window.last < at)
            {
                continue;
            }
            let matched = winner != Some(&plan.id)
                && change
                    .visible
                    .iter()
                    .any(|path| subscription.matches(files, &event, path));
            if matched {
                winner = Some(&plan.id);
            }
            if matched || files.include_unmatched {
                subscription.collect(source, files.scope, &event, &change.visible, matched);
            }
            if source.config.quiet.include_ignored {
                subscription.collect(source, files.scope, &event, &change.ignored, false);
            }
        }
    }

    pub(super) fn ready(&mut self, sources: &[Source], now: Instant) -> Vec<ReadyBatch> {
        let mut result = Vec::new();
        for source in sources {
            let quiet = source.config.quiet;
            let delay = Duration::from_secs(quiet.seconds.into());
            for (plan, trigger, files) in active(source) {
                let Some(subscription) =
                    self.subscriptions.get_mut(&Key::new(source, plan, trigger))
                else {
                    continue;
                };
                let ready = subscription
                    .pending
                    .extract_if(.., |_, window| now >= window.time.last + delay);
                for (_, window) in ready {
                    let mut paths: Vec<_> = window.paths.into_iter().collect();
                    if files.scope == FileScope::Tree {
                        dedup_trees(&mut paths);
                    }
                    result.push(ReadyBatch {
                        source_id: source.id.clone(),
                        plan_id: plan.id.clone(),
                        trigger_id: trigger.id.clone(),
                        event: FileEventRecord {
                            kind: window.kind,
                            path: window.path,
                            from: window.from,
                            first_at: window.time.first_at,
                            last_at: window.time.last_at,
                            count: window.count,
                            scope: files.scope,
                            filter: files.clone(),
                            quiet,
                        },
                        paths,
                    });
                }
            }
        }
        result.sort_by_key(|batch| batch.event.first_at);
        result
    }
}

struct Endpoint<'a> {
    path: &'a str,
    relative: &'a str,
    category: Option<FileCategory>,
    folder: &'a str,
    units: Vec<&'a str>,
}

#[derive(Default)]
struct Change<'a> {
    visible: Vec<Endpoint<'a>>,
    ignored: Vec<Endpoint<'a>>,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

fn dedup_trees(paths: &mut Vec<String>) {
    paths.sort_unstable_by(|a, b| Path::new(a).cmp(Path::new(b)));
    paths.dedup_by(|child, parent| contains_path(parent, child));
}

impl<'a> Change<'a> {
    fn new(sources: &[Source], source: &Source, ignore: &Patterns, event: &'a WatchEvent) -> Self {
        let relative = |path: &'a str| {
            if !path.split('/').all(valid_segment)
                || is_staging_path(path)
                || closest_source(sources, path)?.id != source.id
            {
                return None;
            }
            let root = &source.config.directory;
            if root.is_empty() {
                Some(path)
            } else {
                path.strip_prefix(root)?.strip_prefix('/')
            }
        };
        let mut change = Self::default();
        for path in std::iter::once(event.path.as_str()).chain(event.from.as_deref()) {
            let Some(name) = relative(path) else { continue };
            let endpoints = if ignore.matches(name) {
                &mut change.ignored
            } else {
                &mut change.visible
            };
            endpoints.push(Endpoint {
                path,
                relative: name,
                category: category(name, event.directory),
                folder: if event.directory { path } else { parent(path) },
                units: Vec::new(),
            });
        }
        for unit in &event.candidates {
            let Some(name) = relative(unit) else { continue };
            if !is_music(Path::new(unit)) {
                continue;
            }
            let endpoints = if ignore.matches(name) || change.visible.is_empty() {
                &mut change.ignored
            } else {
                &mut change.visible
            };
            // An album attachment can own audio in several disc directories.
            let index = endpoints
                .iter()
                .position(|p| p.folder == parent(unit))
                .unwrap_or(0);
            if let Some(endpoint) = endpoints.get_mut(index) {
                endpoint.units.push(unit);
            }
        }
        change
    }
}

fn category(path: &str, directory: bool) -> Option<FileCategory> {
    if directory {
        Some(FileCategory::Directory)
    } else if is_music(Path::new(path)) {
        Some(FileCategory::Music)
    } else if is_lyric(path) {
        Some(FileCategory::TrackAttachment)
    } else {
        let ext = extension(path);
        if image_extension(&ext) {
            Some(FileCategory::AlbumImage)
        } else if ext == "cue" || attachments::ordinary(path) {
            Some(FileCategory::AlbumAttachment)
        } else {
            None
        }
    }
}

impl Subscription {
    fn new(files: &FileTrigger, enabled_at: Option<Instant>) -> anyhow::Result<Self> {
        let mut groups = Vec::new();
        for group in &files.groups {
            groups.push((Patterns::new(&group.include)?, Patterns::new(&group.paths)?));
        }
        Ok(Self {
            enabled_at,
            exclude: Patterns::new(&files.exclude)?,
            groups,
            pending: BTreeMap::new(),
        })
    }

    fn matches(&self, files: &FileTrigger, event: &WatchEvent, endpoint: &Endpoint<'_>) -> bool {
        let path = endpoint.relative;
        if self.exclude.matches(path) {
            return false;
        }
        files
            .groups
            .iter()
            .zip(&self.groups)
            .any(|(group, (include, paths))| {
                group.events.contains(&event.kind)
                    && (group.paths.is_empty() || paths.matches(path))
                    && ((!event.directory && group.categories.contains(&FileCategory::AllFiles))
                        || endpoint
                            .category
                            .is_some_and(|kind| group.categories.contains(&kind))
                        || include.matches_file(path))
            })
    }

    fn collect(
        &mut self,
        source: &Source,
        scope: FileScope,
        event: &WatchEvent,
        endpoints: &[Endpoint<'_>],
        matched: bool,
    ) {
        if endpoints.is_empty() || (!matched && self.pending.is_empty()) {
            return;
        }
        let root = source.config.directory.as_str();
        let mode = source.config.quiet.mode;
        if mode == QuietMode::Scope && scope == FileScope::Tree {
            self.collect_tree(endpoints, event, matched);
            return;
        }
        let mut groups = BTreeMap::<&str, BTreeSet<&str>>::new();
        for endpoint in endpoints {
            let targets = match scope {
                FileScope::Unit => endpoint.units.as_slice(),
                FileScope::Folder | FileScope::Tree => std::slice::from_ref(&endpoint.folder),
                FileScope::Source => std::slice::from_ref(&root),
            };
            match mode {
                QuietMode::Source => groups.entry(root).or_default().extend(targets),
                QuietMode::Folder => groups.entry(endpoint.folder).or_default().extend(targets),
                QuietMode::Scope if targets.is_empty() => {
                    // An unassociated marker is still a match, with no audio input.
                    groups.entry(endpoint.path).or_default();
                }
                QuietMode::Scope => {
                    for &target in targets {
                        groups.entry(target).or_default().insert(target);
                    }
                }
            }
        }
        for (key, paths) in groups {
            if matched {
                let window = self
                    .pending
                    .entry(key.into())
                    .or_insert_with(|| Window::new(event));
                window.record(event);
                window.paths.extend(paths.into_iter().map(str::to_owned));
            } else if let Some(window) = self.pending.get_mut(key) {
                window.delay(event.window);
            }
        }
    }

    fn collect_tree(&mut self, endpoints: &[Endpoint<'_>], event: &WatchEvent, matched: bool) {
        // Resolve both sides of a rename before counting the event. They can
        // land in the same open subtree, or one can contain the other.
        let mut roots = Vec::new();
        for endpoint in endpoints {
            let root = Path::new(endpoint.folder)
                .ancestors()
                .filter_map(Path::to_str)
                .find(|dir| self.pending.contains_key(*dir))
                .unwrap_or(endpoint.folder);
            roots.push(root.to_owned());
        }
        dedup_trees(&mut roots);
        for key in roots {
            if let Some(window) = self.pending.get_mut(&key) {
                if matched {
                    window.record(event);
                } else {
                    window.delay(event.window);
                }
            } else if matched {
                let mut window = Window::new(event);
                window.record(event);
                window.paths.insert(key.clone());
                for (_, child) in self
                    .pending
                    .extract_if(.., |path, _| contains_path(&key, path))
                {
                    window.time.merge(child.time);
                    window.count += child.count;
                }
                self.pending.insert(key, window);
            }
        }
    }
}

impl Window {
    fn new(event: &WatchEvent) -> Self {
        Self {
            kind: event.kind,
            path: event.path.clone(),
            from: event.from.clone(),
            time: event.window,
            count: 0,
            paths: BTreeSet::new(),
        }
    }

    fn record(&mut self, event: &WatchEvent) {
        self.time.merge(event.window);
        self.count += 1;
    }

    fn delay(&mut self, time: EventWindow) {
        if time.last > self.time.last {
            self.time.last = time.last;
            self.time.last_at = time.last_at;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::sources::FileEventKind::*;
    use serde_json::{Value, json};

    fn sources(triggers: Value) -> [Source; 1] {
        [Source {
            id: "watch".into(),
            root_key: "library".into(),
            revision: 1,
            config: serde_json::from_value(json!({
                "directory": "Inbox",
                "ignore": [".cache/**"],
                "plans": [{
                    "id": "first", "name": "First", "triggers": triggers,
                    "steps": [{"id":"scan", "task":{"kind":"scan"}, "mode":"whole_directory"}]
                }]
            }))
            .unwrap(),
        }]
    }

    fn music() -> [Source; 1] {
        sources(json!([{"id":"audio", "files":{"groups":[{
            "events":["created","modified","moved","deleted"], "categories":["music"]
        }]}}]))
    }

    fn at(start: Instant, seconds: u64) -> Instant {
        start + Duration::from_secs(seconds)
    }

    fn event(start: Instant, seconds: u64, path: &str) -> WatchEvent {
        WatchEvent {
            source_id: "watch".into(),
            path: path.into(),
            from: None,
            kind: Created,
            directory: false,
            candidates: is_music(Path::new(path))
                .then(|| path.into())
                .into_iter()
                .collect(),
            window: EventWindow::at(at(start, seconds), seconds as i64 * 1000),
        }
    }

    #[test]
    fn last_counted_write_controls_the_deadline_and_only_hits_supply_inputs() {
        let start = Instant::now();
        for (ignored, unmatched, due) in [
            (false, true, 17),
            (false, false, 13),
            (true, false, 19),
            (true, true, 19),
        ] {
            let mut sources = music();
            let config = &mut sources[0].config;
            config.quiet.include_ignored = ignored;
            config.plans[0].triggers[0]
                .files
                .as_mut()
                .unwrap()
                .include_unmatched = unmatched;
            let mut windows = Windows::default();
            for (time, path) in [
                (0, "Inbox/A/01.flac"),
                (3, "Inbox/A/01.flac"),
                (7, "Inbox/B/02.flac.part"),
                (9, "Inbox/.CACHE/03.flac"),
            ] {
                windows.observe(&sources, event(start, time, path));
            }
            assert!(
                windows
                    .ready(&sources, at(start, due) - Duration::from_millis(1))
                    .is_empty()
            );
            let batches = windows.ready(&sources, at(start, due));
            assert_eq!(batches.len(), 1);
            assert_eq!(batches[0].paths, ["Inbox/A/01.flac"]);
            let record = &batches[0].event;
            assert_eq!(
                (record.first_at, record.last_at, record.count),
                (0, (due as i64 - 10) * 1000, 2)
            );
            assert_eq!(record.quiet.seconds, 10);
            assert_eq!(record.quiet.mode, QuietMode::Source);
            windows.observe(&sources, event(start, 20, "Inbox/02.part"));
            windows.observe(&sources, event(start, 21, "Inbox/.cache/01.wav"));
            assert!(windows.is_empty());
            windows.observe(&sources, event(start, 22, "Inbox/New.wav"));
            assert_eq!(
                windows.ready(&sources, at(start, 32))[0].paths,
                ["Inbox/New.wav"]
            );
        }
    }

    #[test]
    fn source_folder_and_actual_scope_can_settle_independently() {
        let start = Instant::now();
        for (mode, scope, early, later) in [
            (QuietMode::Source, FileScope::Unit, 0, 1),
            (QuietMode::Folder, FileScope::Unit, 1, 1),
            (QuietMode::Folder, FileScope::Source, 1, 1),
            (QuietMode::Scope, FileScope::Unit, 2, 1),
            (QuietMode::Scope, FileScope::Folder, 1, 1),
            (QuietMode::Scope, FileScope::Source, 0, 1),
        ] {
            let mut sources = music();
            let config = &mut sources[0].config;
            config.quiet.mode = mode;
            config.plans[0].triggers[0].files.as_mut().unwrap().scope = scope;
            let mut windows = Windows::default();
            for (second, path) in [
                (0, "Inbox/A/1.flac"),
                (1, "Inbox/B/1.flac"),
                (2, "Inbox/A/2.flac"),
                (7, "Inbox/A/1.flac"),
            ] {
                windows.observe(&sources, event(start, second, path));
            }
            let first = windows.ready(&sources, at(start, 12));
            assert_eq!(first.len(), early, "{mode:?} {scope:?}");
            let last = windows.ready(&sources, at(start, 17));
            assert_eq!(last.len(), later, "{mode:?} {scope:?}");
            if scope == FileScope::Source {
                assert_eq!(last[0].paths, ["Inbox"]);
            } else if mode == QuietMode::Folder {
                assert_eq!(first[0].paths, ["Inbox/B/1.flac"]);
                assert_eq!(last[0].paths, ["Inbox/A/1.flac", "Inbox/A/2.flac"]);
            }
            assert!(windows.is_empty());
        }
    }

    #[test]
    fn groups_use_one_endpoint_and_priority_is_per_event_per_plan() {
        let mut sources = sources(json!([
            {"id":"specific", "files":{
                "groups":[
                    {"events":["created","moved"], "include":["flac",".mp3"], "paths":["Downloads/**","From/**"]},
                    {"events":["created"], "categories":["music"], "include":["cover.jpg"], "paths":["Downloads/**"]},
                    {"events":["deleted"], "include":["*.cue"]}
                ],
                "exclude":["**/Temp/**"], "scope":"folder"
            }},
            {"id":"other", "files":{"groups":[{"events":["created"],"categories":["music"]}]}},
            {"id":"done", "files":{"groups":[{"events":["created"],"include":["*.done"]}], "scope":"tree"}}
        ]));
        let mut second = sources[0].config.plans[0].clone();
        second.id = "second".into();
        second.triggers = vec![second.triggers.remove(1)];
        sources[0].config.plans.push(second);
        let start = Instant::now();
        let mut windows = Windows::default();
        for (kind, path) in [
            (Created, "Inbox/Downloads/01.FLAC"),
            (Created, "Inbox/Downloads/Temp/02.mp3"),
            (Created, "Inbox/Downloads/download.DONE"),
            (Created, "Inbox/Downloads/cover.jpg"),
            (Modified, "Inbox/Downloads/01.FLAC"),
            (Deleted, "Inbox/B/disc.cue"),
            (Created, "Inbox/B/download.done/readme.txt"),
        ] {
            let mut change = event(start, 0, path);
            change.kind = kind;
            windows.observe(&sources, change);
        }
        let mut moved = event(start, 0, "Inbox/B/03.mp3");
        moved.kind = Moved;
        moved.from = Some("Inbox/From/03.part".into());
        windows.observe(&sources, moved);
        let batches = windows.ready(&sources, at(start, 10));
        assert_eq!(batches.len(), 4);
        let batch = |plan: &str, trigger: &str| {
            batches
                .iter()
                .find(|b| b.plan_id == plan && b.trigger_id == trigger)
                .unwrap()
        };
        let first = batch("first", "specific");
        assert_eq!(first.event.count, 3);
        assert_eq!(first.paths, ["Inbox/B", "Inbox/Downloads"]);
        assert_eq!(
            batch("first", "other").paths,
            ["Inbox/Downloads/Temp/02.mp3"]
        );
        assert_eq!(batch("first", "done").paths, ["Inbox/Downloads"]);
        assert_eq!(
            batch("second", "other").paths,
            ["Inbox/Downloads/01.FLAC", "Inbox/Downloads/Temp/02.mp3"]
        );
    }

    #[test]
    fn attachment_moves_keep_both_owned_sets_and_deduplicate_candidates() {
        let mut sources = sources(json!([{"id":"lyrics","files":{"groups":[{
            "events":["moved"],"categories":["track_attachment"]
        }]}}]))
        .to_vec();
        let mut nested = sources[0].clone();
        nested.id = "nested".into();
        nested.config.directory = "Inbox/Nested".into();
        nested.config.enabled = false;
        sources.push(nested);
        let start = Instant::now();
        let mut moved = event(start, 0, "Inbox/B/02.zh.LRC");
        moved.kind = Moved;
        moved.from = Some("Inbox/A/01.lrc".into());
        moved.candidates = [
            "Inbox/B/02.wav",
            "Inbox/A/01.flac",
            "Inbox/A/01.flac",
            "Inbox/B/02.mp3",
            "Inbox/.cache/02.mp3",
            "Inbox/Nested/02.mp3",
            "Outside/02.mp3",
            "Inbox/../02.wav",
            "Inbox/B/02.lrc",
        ]
        .map(str::to_owned)
        .to_vec();
        let mut windows = Windows::default();
        windows.observe(&sources, moved.clone());
        windows.observe(&sources, event(start, 7, "Inbox/Nested/02.flac"));
        let batches = windows.ready(&sources, at(start, 10));
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].event.from, moved.from);
        assert_eq!(batches[0].event.path, moved.path);
        assert_eq!(batches[0].event.kind, Moved);
        assert_eq!(batches[0].event.count, 1);
        assert_eq!(
            batches[0].paths,
            ["Inbox/A/01.flac", "Inbox/B/02.mp3", "Inbox/B/02.wav"]
        );
        sources[0].config.quiet.mode = QuietMode::Folder;
        windows.observe(&sources, moved);
        windows.observe(&sources, event(start, 7, "Inbox/B/temp.part"));
        assert_eq!(
            windows.ready(&sources, at(start, 10))[0].paths,
            ["Inbox/A/01.flac"]
        );
        assert_eq!(
            windows.ready(&sources, at(start, 17))[0].paths,
            ["Inbox/B/02.mp3", "Inbox/B/02.wav"]
        );
    }

    #[test]
    fn tree_uses_the_directory_itself_and_counts_descendants_only_inside_the_tree() {
        let mut sources = sources(json!([{"id":"tree","files":{"groups":[{
            "events":["created","moved"], "categories":["directory","album_image","album_attachment"]
        }],"scope":"tree"}}]));
        sources[0].config.quiet.mode = QuietMode::Scope;
        let start = Instant::now();
        let mut windows = Windows::default();
        windows.observe(&sources, event(start, 0, "Inbox/A/Scans/front.JPG"));
        let mut directory = event(start, 1, "Inbox/A");
        directory.directory = true;
        windows.observe(&sources, directory);
        windows.observe(&sources, event(start, 2, "Inbox/AB/1.log"));
        windows.observe(&sources, event(start, 3, "Inbox/A/CD/disc.cue"));
        let mut moved = event(start, 4, "Inbox/A/CD/cover.jpg");
        moved.kind = Moved;
        moved.from = Some("Inbox/A/Scans/front.JPG".into());
        windows.observe(&sources, moved);
        windows.observe(&sources, event(start, 7, "Inbox/A/CD/01.part"));
        let early = windows.ready(&sources, at(start, 12));
        assert_eq!(early.len(), 1);
        assert_eq!(early[0].paths, ["Inbox/AB"]);
        assert!(windows.ready(&sources, at(start, 16)).is_empty());
        let late = windows.ready(&sources, at(start, 17));
        assert_eq!(late.len(), 1);
        assert_eq!(late[0].paths, ["Inbox/A"]);
        assert_eq!((late[0].event.first_at, late[0].event.count), (0, 4));
    }

    #[test]
    fn marker_tree_flows_into_the_job_filter_without_widening_the_scope() {
        use crate::{
            application::queued,
            domain::{jobs::JobKind, sources::JobOrigin},
        };

        let mut sources = sources(json!([{"id":"marker","files":{"groups":[{
            "events":["created"],"include":["*.done"]
        }],"scope":"tree"}}]));
        sources[0].config.ignore = vec!["**/.cache/**".into()];
        let mut windows = Windows::default();
        let start = Instant::now();
        for path in [
            "Inbox/A/end.done",
            "Inbox/A/CD/end.done",
            "Inbox/A/.cache/end.done",
        ] {
            windows.observe(&sources, event(start, 0, path));
        }
        let [batch]: [ReadyBatch; 1] = windows.ready(&sources, at(start, 10)).try_into().unwrap();
        assert_eq!(batch.paths, ["Inbox/A"]);
        assert_eq!(batch.event.count, 2);
        let mut job = queued(JobKind::Scan, "Inbox".into()).unwrap();
        job.origin = Some(JobOrigin {
            file_event: Some(batch.event),
            event_paths: batch.paths,
            ignore: sources[0].config.ignore.clone(),
            ..JobOrigin::default()
        });
        let ignored = job.automation_ignore();
        assert!(!ignored("Inbox/A/CD/01.flac"));
        assert!(ignored("Inbox/A/.cache/01.flac"));
        assert!(ignored("Inbox/AB/01.flac"));
    }

    #[test]
    fn resumed_trigger_skips_buffered_notifications_without_resetting_its_sibling() {
        let enabled = sources(json!([
            {"id":"priority","files":{"groups":[{"events":["created"],"include":["flac"]}]}},
            {"id":"fallback","files":{"groups":[{"events":["created"],"categories":["all_files"]}]}}
        ]));
        let mut paused = enabled.clone();
        paused[0].revision += 1;
        paused[0].config.plans[0].triggers[0].enabled = false;
        let mut windows = Windows::default();
        let start = Instant::now();
        windows.reconcile_at(&[], &enabled, start);
        windows.observe(&enabled, event(start, 0, "Inbox/old.flac"));
        windows.observe(&enabled, event(start, 1, "Inbox/sibling.wav"));
        windows.reconcile_at(&enabled, &paused, at(start, 2));
        windows.reconcile_at(&paused, &enabled, at(start, 4));
        windows.reconcile_at(&enabled, &enabled, at(start, 5));
        windows.observe(&enabled, event(start, 3, "Inbox/delayed.flac"));
        windows.observe(&enabled, event(start, 4, "Inbox/current.flac"));
        let batches = windows.ready(&enabled, at(start, 14));
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].trigger_id, "fallback");
        assert_eq!(
            batches[0].paths,
            ["Inbox/delayed.flac", "Inbox/sibling.wav"]
        );
        assert_eq!(batches[1].trigger_id, "priority");
        assert_eq!(batches[1].paths, ["Inbox/current.flac"]);
        let mut plan_paused = enabled.clone();
        plan_paused[0].config.plans[0].enabled = false;
        let mut source_paused = enabled.clone();
        source_paused[0].config.enabled = false;
        for stopped in [plan_paused, source_paused] {
            let mut windows = Windows::default();
            windows.observe(&enabled, event(start, 15, "Inbox/next.flac"));
            windows.reconcile_at(&enabled, &stopped, at(start, 16));
            windows.observe(&stopped, event(start, 17, "Inbox/stopped.flac"));
            assert!(windows.is_empty());
            windows.reconcile_at(&stopped, &enabled, at(start, 18));
            windows.observe(&enabled, event(start, 17, "Inbox/stopped.flac"));
            assert!(windows.is_empty());
            windows.observe(&enabled, event(start, 18, "Inbox/new.flac"));
            assert!(!windows.is_empty());
        }
    }
}
