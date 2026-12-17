mod ancestors;
mod files;
mod pending;
mod proof;
mod tree;

#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    collections::{BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, Result, ensure};
#[cfg(target_os = "linux")]
use rustix::fs::AtFlags;
#[cfg(target_vendor = "apple")]
use rustix::fs::FileType;
use rustix::fs::{self, Stat};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};

use super::{
    Application, Job, queue,
    recovery::{RecoveryEvidence, is_private_staging_path},
};
use crate::{
    application::{activity::Activity, diagnostics::error_message, telemetry::Telemetry},
    domain::{
        admission::normalized_path,
        cleanup::{
            CleanupCategory::{self, *},
            CleanupEntryKind, CleanupFinding,
            CleanupFindingKind::*,
            CleanupOptions, CleanupRecord,
            CleanupStatus::*,
        },
        music_unit::{is_lyric, stem, stem_key},
        sources::FileScope,
    },
    infrastructure::{
        audio::is_music,
        discovery::{in_scope, valid_segment},
        filesystem::{DirectoryId, PinnedDirectory, cleanup::stamp, lyrics, open_directory},
    },
};
pub(super) use ancestors::{AlbumProtection, AlbumScope, protected_album_now};
use files::{AlbumEvidence, FileOutcome, Layout};
use pending::{PendingFile, PendingScan, Reports};
pub(super) use proof::{CleanupDependency, EntryIdentity, EntryVersion, ScanProof, exact_stamp};
use tree::{DirectoryEntries, Node, Observation, changed, diagnostic, verify_directory};

pub(super) fn link_may_own_lyrics(root: &std::path::Path, path: &str, managed: bool) -> bool {
    files::LinkProbe(super::recovery::observe_link(root, path, managed)).may_own_lyrics()
}

pub(super) struct LibraryMount {
    device: u64,
    #[cfg(target_os = "linux")]
    mount_id: u64,
    #[cfg(target_vendor = "apple")]
    mount_point: [std::ffi::c_char; 1024],
}

impl LibraryMount {
    #[allow(clippy::unnecessary_cast)] // Stat widths vary by platform.
    pub(super) fn open(root: &Path) -> Result<Self> {
        let directory = open_directory(root, "")?;
        Ok(Self {
            device: fs::fstat(&directory)?.st_dev as u64,
            #[cfg(target_os = "linux")]
            mount_id: mount_id(&directory, "", AtFlags::EMPTY_PATH)?,
            #[cfg(target_vendor = "apple")]
            mount_point: fs::fstatfs(&directory)?.f_mntonname,
        })
    }

    #[allow(clippy::unnecessary_cast)] // Stat widths vary by platform.
    pub(super) fn contains(
        &self,
        parent: &PinnedDirectory,
        _name: &str,
        entry: Option<&Stat>,
    ) -> Result<bool> {
        if fs::fstat(parent)?.st_dev as u64 != self.device
            || entry.is_some_and(|entry| entry.st_dev as u64 != self.device)
        {
            return Ok(false);
        }
        #[cfg(target_os = "linux")]
        if mount_id(parent, "", AtFlags::EMPTY_PATH)? != self.mount_id
            || entry.is_some()
                && mount_id(parent, _name, AtFlags::SYMLINK_NOFOLLOW)? != self.mount_id
        {
            return Ok(false);
        }
        #[cfg(target_vendor = "apple")]
        if fs::fstatfs(parent)?.f_mntonname != self.mount_point
            || entry
                .is_some_and(|entry| FileType::from_raw_mode(entry.st_mode) == FileType::Directory)
                && fs::fstatfs(parent.open_child(_name.as_ref())?)?.f_mntonname != self.mount_point
        {
            return Ok(false);
        }
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
fn mount_id(parent: &PinnedDirectory, name: &str, flags: AtFlags) -> Result<u64> {
    let stat = fs::statx(parent, name, flags, fs::StatxFlags::MNT_ID)?;
    ensure!(
        fs::StatxFlags::from_bits_truncate(stat.stx_mask).contains(fs::StatxFlags::MNT_ID),
        "The filesystem did not report a mount ID"
    );
    Ok(stat.stx_mnt_id)
}

pub(super) type IgnorePath = Arc<dyn Fn(&str) -> bool + Send + Sync>;

pub(super) struct ScanInput {
    pub(super) root: PathBuf,
    /// The selected directory is relative to the music root. The empty string selects the root.
    pub(super) directory: String,
    pub(super) options: CleanupOptions,
    pub(super) protected_dirs: Vec<String>,
    pub(super) ignores: IgnorePath,
    pub(super) event_directories: Option<(FileScope, IgnorePath)>,
    #[cfg(test)]
    pub(super) busy_timeout: std::time::Duration,
    pub(super) active_files: Option<Arc<Semaphore>>,
    pub(super) live_activity: Option<(Activity, String)>,
    pub(super) progress: Option<(Telemetry, String)>,
    pub(super) recovery: RecoveryEvidence,
}

pub(super) async fn discover(
    app: &Application,
    job: &Job,
    input: ScanInput,
    writer: mpsc::Sender<CleanupRecord>,
    emit: impl FnMut(CleanupRecord) -> Result<()> + Send + 'static,
    check_cancelled: impl Fn() -> Result<()> + Send + 'static,
) -> Result<()> {
    let saved_waits = app.file_waits(job, pending::STAGE).await?;
    // The ancestor probe is a single bounded read of context outside the
    // selected directory. Acquire its permit before entering blocking I/O.
    let context_slot = if input.directory.contains('/') {
        Some(pending::wait(&writer, app.queue.active_slot()).await??)
    } else {
        None
    };
    let (report, reports) = mpsc::unbounded_channel();
    let known_waits = saved_waits.clone();
    let traversal = queue::spawn_publication(move || {
        let mut scanner = Scanner::new(input, emit, check_cancelled, known_waits);
        scanner.pending.reports = Reports::Stream(report);
        let selected = scanner.selected()?;
        if let Some((directory, observed, layout, artifact)) = selected
            && !scanner.scan_ancestors(&observed, context_slot)?
        {
            scanner.directory(&directory, observed, layout, false, artifact, false)?;
        }
        scanner.pending.reports = Reports::Disabled;
        Ok::<_, anyhow::Error>(scanner)
    });
    let (scanner, due) =
        tokio::join!(traversal, pending::schedule(app, job, reports, saved_waits),);
    let due = due?;
    pending::resolve(app, job, scanner??, &writer, due).await
}

#[cfg(test)]
pub(super) fn scan(
    input: ScanInput,
    emit: impl FnMut(CleanupRecord) -> Result<()>,
    check_cancelled: impl Fn() -> Result<()>,
) -> Result<()> {
    let mut scanner = Scanner::new(input, emit, check_cancelled, HashMap::new());
    scanner.pending.reports = Reports::Fixture(Vec::new());
    if let Some((directory, observed, layout, artifact)) = scanner.selected()?
        && !scanner.scan_ancestors(&observed, None)?
    {
        scanner.directory(&directory, observed, layout, false, artifact, false)?;
    }
    // Synchronous fixtures exercise the traversal and completion with a single
    // follow-up probe. HTTP tests exercise the production scheduler and waits.
    let Reports::Fixture(reports) = std::mem::take(&mut scanner.pending.reports) else {
        unreachable!("test file reports")
    };
    for (file, initial) in reports {
        let result = scanner.attempt_file(&file)?;
        let result = if result.busy && !scanner.input.busy_timeout.is_zero() {
            initial
        } else {
            result
        };
        scanner.settle_file(file, result)?;
    }
    (scanner.check_cancelled)()
}

impl ScanInput {
    fn ignores_directory(&self, path: &str) -> bool {
        let filter = self
            .event_directories
            .as_ref()
            .map_or(&self.ignores, |(_, filter)| filter);
        filter(path)
    }

    fn traversal_only(&self, path: &str) -> bool {
        self.event_directories.as_ref().is_some_and(|(scope, _)| {
            matches!(scope, FileScope::Unit | FileScope::Folder) || (self.ignores)(path)
        })
    }
}

struct Scanner<Emit, Cancel> {
    input: ScanInput,
    selected_ancestors: Vec<DirectoryId>,
    protected_roots: Vec<PathBuf>,
    context_remaining: Option<Cell<usize>>,
    context_file: bool,
    inherited_protection: Option<String>,
    own_workspace: Option<String>,
    emit: Emit,
    check_cancelled: Cancel,
    pending: PendingScan,
    saved_paths: HashSet<String>,
    saved_branches: HashMap<String, BTreeSet<String>>,
    claimed_read: bool,
}

#[derive(Default)]
struct Coverage {
    music: bool,
    empty: bool,
    album_material: bool,
    gap: Option<CleanupFinding>,
    busy: bool,
    automatic_removal: Option<CleanupDependency>,
}

#[derive(Default)]
struct DirectoryResult {
    coverage: Coverage,
    node: Option<Node>,
    waiting: bool,
}

struct DirectoryState {
    observed: Observation,
    names: Vec<Vec<u8>>,
    children_count: usize,
    node: Node,
    coverage: Coverage,
    evidence: AlbumEvidence,
    dependencies: Vec<CleanupDependency>,
    files: Vec<Node>,
    audio_links: Vec<Observation>,
    waited: bool,
    layout: Layout,
    retain: bool,
    artifact: bool,
    defer_empty: bool,
    album_possible: bool,
    inherited: bool,
    hold: bool,
    waiting: usize,
}

impl DirectoryState {
    fn add_child(&mut self, layout: Layout, result: DirectoryResult) {
        if result.waiting {
            // A descendant with a pending file read is physically nonempty.
            self.coverage.empty = false;
            self.waiting += 1;
            return;
        }
        let coverage = result.coverage;
        if layout.is_album_layout() {
            let evidence = if coverage.album_material {
                AlbumEvidence::Strong
            } else {
                AlbumEvidence::Weak
            };
            self.evidence = self.evidence.max(evidence);
            self.coverage.album_material |= coverage.album_material;
        }
        self.coverage.music |= coverage.music;
        self.coverage.empty &= coverage.empty;
        self.coverage.busy |= coverage.busy;
        self.dependencies.extend(coverage.automatic_removal);
        if self.coverage.gap.is_none() {
            self.coverage.gap = coverage.gap;
        }
        self.node.children.extend(result.node);
    }

    fn add_file(&mut self, result: FileOutcome) {
        self.evidence = self.evidence.max(result.evidence);
        self.coverage.album_material |= result.evidence != AlbumEvidence::None;
        self.coverage.music |= result.music;
        self.coverage.busy |= result.busy;
        if self.coverage.gap.is_none() {
            self.coverage.gap = result.gap;
        }
        self.files.push(result.node);
    }
}

impl<Emit, Cancel> Scanner<Emit, Cancel>
where
    Emit: FnMut(CleanupRecord) -> Result<()>,
    Cancel: Fn() -> Result<()>,
{
    fn new(
        input: ScanInput,
        emit: Emit,
        check_cancelled: Cancel,
        saved_waits: HashMap<String, i64>,
    ) -> Self {
        let protected_roots = std::iter::once(&input.directory)
            .chain(&input.protected_dirs)
            .map(|path| normalized_path(path))
            .collect();
        let saved_paths: HashSet<_> = saved_waits.into_keys().collect();
        let mut saved_branches: HashMap<String, BTreeSet<String>> = HashMap::new();
        for path in &saved_paths {
            let mut branch = path.as_str();
            while !branch.is_empty() {
                let parent = parent_path(branch);
                saved_branches
                    .entry(parent.to_owned())
                    .or_default()
                    .insert(branch.to_owned());
                branch = parent;
            }
        }
        Self {
            input,
            selected_ancestors: Vec::new(),
            protected_roots,
            context_remaining: None,
            context_file: false,
            inherited_protection: None,
            own_workspace: None,
            emit,
            check_cancelled,
            pending: PendingScan::default(),
            saved_paths,
            saved_branches,
            claimed_read: false,
        }
    }

    fn selected(&mut self) -> Result<Option<(PinnedDirectory, Observation, Layout, bool)>> {
        (self.check_cancelled)()?;
        ensure!(
            !self.input.options.categories.is_empty(),
            "select at least one cleanup category"
        );
        for scope in std::iter::once(&self.input.directory).chain(&self.input.protected_dirs) {
            ensure!(
                scope.is_empty() || scope.split('/').all(valid_segment),
                "invalid root-relative cleanup scope {scope:?}"
            );
        }
        let Some(artifact) = self.entry_access(&self.input.directory, true) else {
            return Ok(None);
        };
        let directory =
            open_directory(&self.input.root, &self.input.directory).with_context(|| {
                format!("open selected cleanup directory {:?}", self.input.directory)
            })?;
        self.selected_ancestors.clone_from(&directory.ancestors);
        let observed = Observation::directory(self.input.directory.clone(), &directory)?;
        let layout = self
            .input
            .directory
            .split('/')
            .filter(|name| !name.is_empty())
            .fold(Layout::Ordinary, Layout::child);
        Ok(Some((directory, observed, layout, artifact)))
    }

    fn enabled(&self, category: CleanupCategory) -> bool {
        !self.context_file && self.input.options.categories.contains(&category)
    }

    fn automatic_removal(&self, node: &Node) -> Option<CleanupDependency> {
        let entry = &node.member.entry;
        let force = self.input.options.force_invalid_symlinks
            && self.input.options.auto_clean.contains(&InvalidSymlink)
            && entry.kind == CleanupEntryKind::Symlink
            && matches!(node.findings.as_slice(), [finding] if finding.kind == TargetParentMissing);
        if !entry.selectable
            || node.status != Pending && !(node.status == NeedsConfirmation && force)
            || !node.categories.iter().any(|category| {
                *category != EmptyEmbeddedLyrics && self.input.options.auto_clean.contains(category)
            })
        {
            return None;
        }
        Some(CleanupDependency {
            path: entry.path.clone(),
            stamp: exact_stamp(node.member.stamp.as_deref()?).to_owned(),
        })
    }

    fn entry_access(&self, path: &str, directory: bool) -> Option<bool> {
        let ignored = if directory {
            self.input.ignores_directory(path)
        } else {
            (self.input.ignores)(path)
        };
        if ignored || self.input.recovery.protects(path) {
            return None;
        }
        let artifact = !path.is_empty() && self.input.recovery.artifact(&self.input.root, path);
        (!is_private_staging_path(path) || artifact).then_some(artifact)
    }

    fn protected_root_in(&self, path: &str) -> bool {
        let path = normalized_path(path);
        self.protected_roots
            .iter()
            .any(|root| root.starts_with(&path))
    }

    fn bound_directory(&self, path: &str) -> Result<PinnedDirectory> {
        let current = open_directory(&self.input.root, path)?;
        if in_scope(&self.input.directory, path) {
            ensure!(
                current.ancestors.starts_with(&self.selected_ancestors),
                "selected cleanup directory changed during scan"
            );
        } else {
            ensure!(
                self.context_remaining.is_some(),
                "cleanup directory is outside the selected scope"
            );
            if in_scope(path, &self.input.directory) {
                ensure!(
                    self.selected_ancestors.starts_with(&current.ancestors),
                    "cleanup ancestor changed during scan"
                );
            }
        }
        Ok(current)
    }

    fn send(&mut self, record: CleanupRecord) -> Result<()> {
        (self.check_cancelled)()?;
        if record.candidate.entry.kind == CleanupEntryKind::Directory
            && self.input.traversal_only(&record.candidate.entry.path)
        {
            return Ok(());
        }
        (self.emit)(record)
    }

    fn directory(
        &mut self,
        directory: &PinnedDirectory,
        observed: Observation,
        layout: Layout,
        retain: bool,
        artifact: bool,
        defer_empty: bool,
    ) -> Result<DirectoryResult> {
        (self.check_cancelled)()?;
        let in_selection = in_scope(&self.input.directory, &observed.path);
        let check_listing = || self.check_listing_entry(&observed.path);
        let discovered = || {
            if in_selection
                && self.context_remaining.is_none()
                && let Some((telemetry, job_id)) = &self.input.progress
            {
                telemetry.advance_progress(job_id, 1);
            }
        };
        let listing = DirectoryEntries::read(directory, &observed, check_listing, discovered)?;
        let mut node = Node::new(&observed);
        node.member.entry.selectable =
            !self.protected_root_in(&observed.path) && !self.input.traversal_only(&observed.path);
        node.findings = listing.findings;
        node.recognized = layout.is_album_layout();

        // Decide if a directory can absorb its children before entering any of them.
        // Ordinary child directories do not supply album evidence to their parent.
        let has_audio = listing.children.iter().any(Observation::is_audio_file);
        let saved_branches = self.saved_branches.get(&observed.path);
        let album_possible = !observed.path.is_empty()
            && !layout.is_album_layout()
            && (!node.findings.is_empty()
                || listing
                    .children
                    .iter()
                    .any(|item| files::possible_album_member(item, layout))
                || saved_branches.into_iter().flatten().any(|path| {
                    let name = basename(path);
                    if self.saved_paths.contains(path) {
                        files::possible_album_file(name, layout)
                    } else {
                        layout.child(name).is_album_layout()
                    }
                }));
        let inherited =
            self.inherited_protection.is_some() && observed.path == self.input.directory;
        let hold = retain || album_possible || artifact || inherited;
        let hold_empty_children = node.member.entry.selectable
            && self.enabled(EmptyDirectory)
            && node.findings.is_empty()
            && listing
                .children
                .iter()
                .all(|entry| entry.kind == CleanupEntryKind::Directory);

        let mut audio_stems = HashSet::new();
        let mut audio_links = HashMap::new();
        for entry in listing
            .children
            .iter()
            .filter(|entry| entry.is_audio_name())
        {
            let may_own = match entry.kind {
                CleanupEntryKind::File => true,
                CleanupEntryKind::Symlink if self.entry_access(&entry.path, false).is_some() => {
                    let probe = self.probe_link(directory, entry)?;
                    let may_own = probe.may_own_lyrics();
                    audio_links.insert(entry.path.as_str(), probe);
                    may_own
                }
                // An excluded link may still own lyrics.
                CleanupEntryKind::Symlink => true,
                _ => false,
            };
            if may_own {
                audio_stems.insert(stem_key(stem(entry.name())));
            }
        }

        let mut state = DirectoryState {
            observed,
            names: listing.names,
            children_count: listing.children.len(),
            coverage: Coverage {
                music: has_audio,
                empty: !self.protected_root_in(&node.member.entry.path),
                gap: node.findings.first().cloned(),
                ..Coverage::default()
            },
            evidence: if layout.is_album_layout() {
                AlbumEvidence::Weak
            } else {
                AlbumEvidence::None
            },
            node,
            dependencies: Vec::new(),
            files: Vec::new(),
            audio_links: Vec::new(),
            waited: false,
            layout,
            retain,
            artifact,
            defer_empty,
            album_possible,
            inherited,
            hold,
            waiting: 0,
        };

        // A missing saved file (or any missing branch leading to it) is a
        // coverage gap. A substitute of a different type must not be scanned.
        let mut rejected = HashSet::new();
        if let Some(branches) = saved_branches {
            for path in branches {
                let kind = if self.saved_paths.contains(path) {
                    CleanupEntryKind::File
                } else {
                    CleanupEntryKind::Directory
                };
                if !listing
                    .children
                    .binary_search_by(|entry| entry.path.cmp(path))
                    .is_ok_and(|index| listing.children[index].kind == kind)
                {
                    if kind == CleanupEntryKind::File && is_music(Path::new(path)) {
                        audio_stems.insert(stem_key(stem(basename(path))));
                    }
                    rejected.insert(path.clone());
                    state.add_file(FileOutcome::missing(path, kind));
                }
            }
        }

        for entry in listing
            .children
            .iter()
            .filter(|entry| entry.kind == CleanupEntryKind::Directory)
        {
            (self.check_cancelled)()?;
            if rejected.contains(&entry.path)
                || self.own_workspace.as_deref() == Some(entry.path.as_str())
            {
                continue;
            }
            let Some(artifact) = self.entry_access(&entry.path, true) else {
                state
                    .coverage
                    .gap
                    .get_or_insert_with(|| excluded_finding(&entry.path));
                state.coverage.empty = false;
                continue;
            };
            let child_layout = layout.child(entry.name());
            let child = match directory
                .open_child(entry.name().as_ref())
                .and_then(|child| {
                    entry.verify_open(&child)?;
                    ensure!(
                        !child.ancestors[..child.ancestors.len() - 1]
                            .contains(child.ancestors.last().expect("child directory identity")),
                        "directory traversal encountered an ancestor again"
                    );
                    Ok(child)
                }) {
                Ok(child) => self.directory(
                    &child,
                    entry.clone(),
                    child_layout,
                    hold,
                    artifact,
                    hold_empty_children,
                )?,
                Err(error) => self.unreadable(entry, error, hold)?,
            };
            state.add_child(child_layout, child);
        }

        for entry in listing
            .children
            .iter()
            .filter(|entry| entry.kind != CleanupEntryKind::Directory)
        {
            (self.check_cancelled)()?;
            state.coverage.empty = false;
            if rejected.contains(&entry.path) {
                continue;
            }
            if self.protected_root_in(&entry.path) {
                state
                    .coverage
                    .gap
                    .get_or_insert_with(|| excluded_finding(&entry.path));
                continue;
            }
            let Some(artifact) = self.entry_access(&entry.path, false) else {
                state
                    .coverage
                    .gap
                    .get_or_insert_with(|| excluded_finding(&entry.path));
                continue;
            };
            let orphan_lyric = in_selection
                && is_lyric(entry.name())
                && self.enabled(OrphanLyrics)
                && state.node.findings.is_empty()
                && !lyrics::has_owner(entry.name(), &audio_stems);
            // Ancestor observations contribute album evidence without cleanup
            // category matches or live queue wait entries.
            self.context_file = !in_selection;
            let file = if self.saved_paths.contains(&entry.path) {
                if self.context_remaining.is_some() {
                    Ok(FileOutcome::failed(
                        entry,
                        "Saved cleanup read requires verification".into(),
                    ))
                } else {
                    Ok(FileOutcome::queued(entry))
                }
            } else {
                match audio_links.remove(entry.path.as_str()) {
                    Some(probe) => {
                        state.audio_links.push(entry.clone());
                        Ok(self.file_from_link_probe(entry, artifact, probe))
                    }
                    None => self.file(directory, entry, layout, orphan_lyric, hold, artifact),
                }
            };
            self.context_file = false;
            let outcome = file?;
            if self.context_remaining.is_none() && pending::should_wait(&outcome) {
                if outcome.busy {
                    self.note_busy(&entry.path);
                }
                self.pending.reports.send((
                    PendingFile {
                        observed: entry.clone(),
                        parent: state.observed.clone(),
                        layout,
                        orphan_lyric,
                        inspect_album: hold,
                        artifact,
                    },
                    outcome,
                ))?;
                state.waiting += 1;
            } else {
                state.add_file(outcome);
            }
        }

        self.verify_listing(directory, &mut state)?;
        if state.waiting != 0 {
            if !hold {
                for child in std::mem::take(&mut state.node.children) {
                    self.deliver(child)?;
                }
                // These leaf findings depend on this listing, not on another
                // leaf's contents. Keep their proofs for automatic ancestors.
                self.publish_files(directory, &mut state)?;
            }
            state.waited = true;
            self.pending
                .directories
                .insert(state.observed.path.clone(), state);
            return Ok(DirectoryResult {
                waiting: true,
                ..DirectoryResult::default()
            });
        }
        self.finish_directory(directory, state)
    }

    fn verify_listing(
        &self,
        directory: &PinnedDirectory,
        state: &mut DirectoryState,
    ) -> Result<()> {
        let observed = &state.observed;
        if let Err(error) = self.bound_directory(&observed.path).and_then(|current| {
            ensure!(
                current.ancestors == directory.ancestors,
                changed(&observed.path)
            );
            verify_directory(&current, observed, &state.names, || {
                self.check_listing_entry(&observed.path)
            })
        }) {
            (self.check_cancelled)()?;
            if error.is::<ancestors::ContextLimit>() {
                return Err(error);
            }
            let issue = diagnostic(IncompleteCoverage, &observed.path, error_message(&error));
            state.coverage.gap = Some(issue.clone());
            state.node.findings.push(issue);
            state.node.invalidate();
            state.files.clear();
        }
        Ok(())
    }

    fn publish_files(
        &mut self,
        directory: &PinnedDirectory,
        state: &mut DirectoryState,
    ) -> Result<()> {
        for mut child in std::mem::take(&mut state.files) {
            (self.check_cancelled)()?;
            let path = &child.member.entry.path;
            if state.node.member.stamp.is_none() && child.status != ScanIssue {
                continue;
            }
            if child.categories.contains(&OrphanLyrics)
                && (!state.node.findings.is_empty()
                    || self.alias_owns_lyric(directory, state, basename(path))?)
            {
                child
                    .categories
                    .retain(|category| *category != OrphanLyrics);
            }
            if !child.categories.is_empty()
                && let Some(expected) = child.member.stamp.as_ref()
                && !tree::stat_child(directory, basename(path))
                    .is_ok_and(|stat| stamp(&stat) == exact_stamp(expected))
            {
                child.findings.push(diagnostic(
                    ReadError,
                    path,
                    "File changed before the result was recorded",
                ));
                child.invalidate();
                child.status = ScanIssue;
                state
                    .coverage
                    .gap
                    .get_or_insert_with(|| child.findings[0].clone());
            }
            state.dependencies.extend(self.automatic_removal(&child));
            self.deliver(child)?;
        }
        Ok(())
    }

    fn alias_owns_lyric(
        &self,
        directory: &PinnedDirectory,
        state: &DirectoryState,
        lyric: &str,
    ) -> Result<bool> {
        if !state.waited {
            return Ok(false);
        }
        let mut stems = HashSet::new();
        for entry in &state.audio_links {
            if self.probe_link(directory, entry)?.may_own_lyrics() {
                stems.insert(stem_key(stem(entry.name())));
            }
        }
        Ok(lyrics::has_owner(lyric, &stems))
    }

    fn finish_directory(
        &mut self,
        directory: &PinnedDirectory,
        mut state: DirectoryState,
    ) -> Result<DirectoryResult> {
        if state.hold {
            state.node.children.append(&mut state.files);
        } else {
            self.publish_files(directory, &mut state)?;
        }
        let DirectoryState {
            observed,
            mut node,
            mut coverage,
            evidence,
            dependencies,
            retain,
            artifact,
            defer_empty,
            album_possible,
            inherited,
            hold,
            children_count,
            waited,
            ..
        } = state;
        coverage.empty &= coverage.gap.is_none();
        let album = album_possible
            && !coverage.music
            && (evidence != AlbumEvidence::None
                || !node.findings.is_empty()
                || coverage.gap.is_some());

        if hold
            && !retain
            && node.member.stamp.is_some()
            && let Err(error) = self
                .verify_members(directory, &node, waited)
                .and_then(|()| {
                    let current = self.bound_directory(&observed.path)?;
                    ensure!(
                        current.ancestors == directory.ancestors,
                        changed(&observed.path)
                    );
                    observed.verify_directory(&current)
                })
        {
            (self.check_cancelled)()?;
            let issue = diagnostic(IncompleteCoverage, &observed.path, error_message(&error));
            coverage.gap = Some(issue.clone());
            coverage.empty = false;
            node.findings.push(issue);
            node.invalidate();
        }

        node.member.entry.selectable &= coverage.gap.is_none();
        if album || artifact || inherited {
            self.classify_group(&mut node, &coverage, evidence, album, artifact);
            if coverage.empty
                && self.enabled(EmptyDirectory)
                && (!album || node.status == Pending || self.enabled(OrphanAlbumAttachments))
            {
                node.categories.push(EmptyDirectory);
            }
        } else if !node.findings.is_empty() {
            node.status = ScanIssue;
            // A locally incomplete listing could have concealed a matching
            // audio file or a direct album marker.
            if hold || node.member.stamp.is_none() {
                node.suppress_descendants = true;
            }
        } else if coverage.empty && self.enabled(EmptyDirectory) {
            node.categories.push(EmptyDirectory);
            node.suppress_descendants = true;
            if defer_empty {
                // An empty parent can represent this complete subtree.
                coverage.automatic_removal = self.automatic_removal(&node);
                return Ok(DirectoryResult {
                    coverage,
                    node: Some(node),
                    waiting: false,
                });
            }
        } else if !hold
            && self.enabled(EmptyDirectory)
            && self.input.options.auto_clean.contains(&EmptyDirectory)
            && coverage.gap.is_none()
            && node.member.entry.selectable
            && !dependencies.is_empty()
            && dependencies.len() == children_count
            && let Some(encoded) = &mut node.member.stamp
            && let Some(mut proof) = ScanProof::decode(encoded)
        {
            proof.dependencies = dependencies;
            *encoded = proof.encode();
            node.categories.push(EmptyDirectory);
        }

        coverage.automatic_removal = self.automatic_removal(&node);

        if retain {
            Ok(DirectoryResult {
                coverage,
                node: Some(node),
                waiting: false,
            })
        } else {
            self.deliver(node)?;
            Ok(DirectoryResult {
                coverage,
                node: None,
                waiting: false,
            })
        }
    }

    fn unreadable(
        &mut self,
        entry: &Observation,
        error: anyhow::Error,
        retain: bool,
    ) -> Result<DirectoryResult> {
        let finding = diagnostic(IncompleteCoverage, &entry.path, error_message(&error));
        let mut node = Node::new(entry);
        node.invalidate();
        node.status = ScanIssue;
        node.findings.push(finding.clone());
        let coverage = Coverage {
            gap: Some(finding),
            ..Coverage::default()
        };
        if retain {
            Ok(DirectoryResult {
                coverage,
                node: Some(node),
                waiting: false,
            })
        } else {
            self.deliver(node)?;
            Ok(DirectoryResult {
                coverage,
                node: None,
                waiting: false,
            })
        }
    }

    fn classify_group(
        &self,
        node: &mut Node,
        coverage: &Coverage,
        evidence: AlbumEvidence,
        album: bool,
        artifact: bool,
    ) {
        let path = &node.member.entry.path;
        let mut findings = Vec::new();
        if album && evidence == AlbumEvidence::Weak {
            findings.push(CleanupFinding {
                kind: WeakAlbumEvidence,
                path: path.clone(),
                detail: None,
            });
        }
        if album {
            node.album_findings(path, &mut findings);
        }
        if let Some(ancestor) = self
            .inherited_protection
            .as_deref()
            .filter(|_| path == &self.input.directory)
        {
            findings.push(diagnostic(
                ProtectedDirectory,
                ancestor,
                "Album context outside the selected directory could not be verified",
            ));
        } else if self.protected_root_in(path) {
            findings.push(ancestors::protection_finding(path));
        }

        let mut status = if findings.is_empty() {
            Pending
        } else {
            NeedsConfirmation
        };
        if let Some(gap) = &coverage.gap {
            if !node.findings.contains(gap) && !findings.contains(gap) {
                node.findings.push(gap.clone());
            }
            status = ScanIssue;
        }
        if album && evidence != AlbumEvidence::None && self.enabled(OrphanAlbumAttachments) {
            node.categories.push(OrphanAlbumAttachments);
        }
        if artifact && self.enabled(TemporaryArtifact) {
            node.categories.push(TemporaryArtifact);
        }
        // Retain protected scopes even when their album category is disabled.
        node.suppress_descendants = !node.categories.is_empty() || status != Pending;
        node.status = status;
        node.findings.extend(findings);
    }

    fn verify_members(
        &self,
        directory: &PinnedDirectory,
        node: &Node,
        recheck_links: bool,
    ) -> Result<()> {
        for child in &node.children {
            (self.check_cancelled)()?;
            let Some(expected) = child.member.stamp.as_deref() else {
                continue;
            };
            let path = &child.member.entry.path;
            let name = basename(path);
            if stamp(&tree::stat_child(directory, name)?) != exact_stamp(expected) {
                return Err(changed(path));
            }
            if recheck_links && let Some(link) = &child.member.entry.link {
                let current = super::recovery::observe_link(&self.input.root, path, link.managed)?;
                ensure!(
                    current.matches(directory, exact_stamp(expected))
                        && current.link == *link
                        && current.target.finding()
                            == ScanProof::decode(expected).and_then(|proof| proof.link_finding)
                        && child.link_can_own_lyrics
                            == files::target_can_own_lyrics(current.target),
                    changed(path)
                );
            }
            if child.member.entry.kind == CleanupEntryKind::Directory {
                let child_dir = directory.open_child(name.as_ref())?;
                ensure!(
                    stamp(&fs::fstat(&child_dir)?) == exact_stamp(expected),
                    changed(path)
                );
                self.verify_members(&child_dir, child, recheck_links)?;
                ensure!(
                    stamp(&fs::fstat(&child_dir)?) == exact_stamp(expected),
                    changed(path)
                );
            }
        }
        Ok(())
    }

    fn deliver(&mut self, mut node: Node) -> Result<()> {
        if node.suppress_descendants {
            if !node.categories.is_empty()
                || node.status == ScanIssue
                || (node.status == NeedsConfirmation && !node.member.entry.selectable)
            {
                let members = node.take_members();
                self.send(node.record(members))?;
            }
            return Ok(());
        }
        for child in std::mem::take(&mut node.children) {
            self.deliver(child)?;
        }
        if !node.categories.is_empty() || node.status == ScanIssue {
            self.send(node.record(Vec::new()))?;
        }
        Ok(())
    }
}

fn excluded_finding(path: &str) -> CleanupFinding {
    diagnostic(
        IncompleteCoverage,
        path,
        "Scope protected by exclusions or the recovery namespace",
    )
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

fn parent_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}
