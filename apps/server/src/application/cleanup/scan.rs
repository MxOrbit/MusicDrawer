mod ancestors;
mod files;
mod proof;
mod tree;

#[cfg(test)]
mod tests;

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
#[cfg(target_os = "linux")]
use rustix::fs::AtFlags;
#[cfg(target_vendor = "apple")]
use rustix::fs::FileType;
use rustix::fs::{self, Stat};
use tokio::sync::Semaphore;

use super::recovery::{RecoveryEvidence, is_private_staging_path};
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
        discovery::{in_scope, valid_segment},
        filesystem::{DirectoryId, PinnedDirectory, cleanup::stamp, lyrics, open_directory},
    },
};
pub(super) use ancestors::protected_album_now;
use files::{AlbumEvidence, Layout};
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
    pub(super) busy_timeout: Duration,
    pub(super) active_files: Option<Arc<Semaphore>>,
    pub(super) live_activity: Option<(Activity, String)>,
    pub(super) progress: Option<(Telemetry, String)>,
    pub(super) recovery: RecoveryEvidence,
}

pub(super) fn scan(
    input: ScanInput,
    emit: impl FnMut(CleanupRecord) -> Result<()>,
    check_cancelled: impl Fn() -> Result<()>,
) -> Result<()> {
    check_cancelled()?;
    ensure!(
        !input.options.categories.is_empty(),
        "select at least one cleanup category"
    );
    for scope in std::iter::once(&input.directory).chain(&input.protected_dirs) {
        ensure!(
            scope.is_empty() || scope.split('/').all(valid_segment),
            "invalid root-relative cleanup scope {scope:?}"
        );
    }
    if input.ignores_directory(&input.directory) {
        return Ok(());
    }
    let selected = open_directory(&input.root, &input.directory)
        .with_context(|| format!("open selected cleanup directory {:?}", input.directory))?;
    let observed = Observation::directory(input.directory.clone(), &selected)?;
    let layout = input
        .directory
        .split('/')
        .filter(|component| !component.is_empty())
        .fold(Layout::Ordinary, Layout::child);
    let protected_roots = std::iter::once(&input.directory)
        .chain(&input.protected_dirs)
        .map(|path| normalized_path(path))
        .collect();
    let mut scanner = Scanner {
        input,
        selected_ancestors: selected.ancestors.clone(),
        protected_roots,
        selected_layout: layout.is_album_layout(),
        context_remaining: None,
        context_file: false,
        inherited_protection: None,
        own_workspace: None,
        live_check: false,
        emit,
        check_cancelled,
        busy_since: HashMap::new(),
        retries: Vec::new(),
        retrying: false,
    };
    if let Some(artifact) = scanner.entry_access(&observed.path, true) {
        scanner.scan_scope(&selected, observed, layout, artifact)?;
    }
    scanner.retry()?;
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
    selected_layout: bool,
    context_remaining: Option<Cell<usize>>,
    context_file: bool,
    inherited_protection: Option<String>,
    own_workspace: Option<String>,
    live_check: bool,
    emit: Emit,
    check_cancelled: Cancel,
    busy_since: HashMap<String, Instant>,
    retries: Vec<Retry>,
    retrying: bool,
}

enum Retry {
    Directory {
        observed: Observation,
        layout: Layout,
        artifact: bool,
    },
    File {
        observed: Observation,
        parent_stamp: String,
        layout: Layout,
        orphan_lyric: bool,
        artifact: bool,
    },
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

struct DirectoryResult {
    coverage: Coverage,
    node: Option<Node>,
}

impl<Emit, Cancel> Scanner<Emit, Cancel>
where
    Emit: FnMut(CleanupRecord) -> Result<()>,
    Cancel: Fn() -> Result<()>,
{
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
                && !self.retrying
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
        let album_possible = !observed.path.is_empty()
            && !(in_selection && self.selected_layout)
            && !layout.is_album_layout()
            && (!node.findings.is_empty()
                || listing
                    .children
                    .iter()
                    .any(|item| files::possible_album_member(item, layout)));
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

        let mut coverage = Coverage {
            music: has_audio,
            empty: !self.protected_root_in(&observed.path),
            gap: node.findings.first().cloned(),
            ..Coverage::default()
        };
        let mut evidence = if layout.is_album_layout() {
            AlbumEvidence::Weak
        } else {
            AlbumEvidence::None
        };
        let mut dependencies = Vec::new();

        for entry in listing
            .children
            .iter()
            .filter(|entry| entry.kind == CleanupEntryKind::Directory)
        {
            (self.check_cancelled)()?;
            if self.own_workspace.as_deref() == Some(entry.path.as_str()) {
                continue;
            }
            let Some(artifact) = self.entry_access(&entry.path, true) else {
                coverage
                    .gap
                    .get_or_insert_with(|| excluded_finding(&entry.path));
                coverage.empty = false;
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
            if child_layout.is_album_layout() {
                let from_layout = if child.coverage.album_material {
                    AlbumEvidence::Strong
                } else {
                    AlbumEvidence::Weak
                };
                evidence = evidence.max(from_layout);
            }
            coverage.album_material |=
                child_layout.is_album_layout() && child.coverage.album_material;
            coverage.music |= child.coverage.music;
            coverage.empty &= child.coverage.empty;
            coverage.busy |= child.coverage.busy;
            dependencies.extend(child.coverage.automatic_removal);
            if coverage.gap.is_none() {
                coverage.gap = child.coverage.gap;
            }
            node.children.extend(child.node);
        }

        // Keep direct leaf findings until the listing has been rechecked. Orphan
        // status depends on the complete set of potential owners in this directory.
        let prior_children = node.children.len();
        let mut deferred_files = Vec::new();
        for entry in listing
            .children
            .iter()
            .filter(|entry| entry.kind != CleanupEntryKind::Directory)
        {
            (self.check_cancelled)()?;
            coverage.empty = false;
            if self.protected_root_in(&entry.path) {
                coverage
                    .gap
                    .get_or_insert_with(|| excluded_finding(&entry.path));
                continue;
            }
            let Some(artifact) = self.entry_access(&entry.path, false) else {
                coverage
                    .gap
                    .get_or_insert_with(|| excluded_finding(&entry.path));
                continue;
            };
            let orphan_lyric = in_selection
                && is_lyric(entry.name())
                && self.enabled(OrphanLyrics)
                && node.findings.is_empty()
                && !lyrics::has_owner(entry.name(), &audio_stems);
            // Ancestor observations contribute album evidence without cleanup
            // category matches or live queue wait entries.
            self.context_file = !in_selection;
            let file = match audio_links.remove(entry.path.as_str()) {
                Some(probe) => Ok(self.file_from_link_probe(entry, artifact, probe)),
                None => self.file(directory, entry, layout, orphan_lyric, hold, artifact),
            };
            self.context_file = false;
            let file = file?;
            evidence = evidence.max(file.evidence);
            coverage.album_material |= file.evidence != AlbumEvidence::None;
            coverage.music |= file.music;
            coverage.busy |= file.busy;
            if coverage.gap.is_none() {
                coverage.gap = file.gap;
            }
            if file.busy && !hold && !self.retrying {
                deferred_files.push(Retry::File {
                    observed: entry.clone(),
                    parent_stamp: observed.stamp.clone(),
                    layout,
                    orphan_lyric,
                    artifact,
                });
            } else {
                node.children.push(file.node);
            }
        }

        if let Err(error) = self.bound_directory(&observed.path).and_then(|current| {
            ensure!(
                current.ancestors == directory.ancestors,
                "directory binding changed"
            );
            verify_directory(&current, &observed, &listing.names, || {
                self.check_listing_entry(&observed.path)
            })
        }) {
            // Cancellation may have interrupted the verification itself.
            (self.check_cancelled)()?;
            if error.is::<ancestors::ContextLimit>() {
                return Err(error);
            }
            let issue = diagnostic(IncompleteCoverage, &observed.path, error_message(&error));
            coverage.gap = Some(issue.clone());
            node.findings.push(issue);
            node.invalidate();
        } else if !hold {
            self.retries.extend(deferred_files);
            for child in &mut node.children[prior_children..] {
                (self.check_cancelled)()?;
                let path = &child.member.entry.path;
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
                }
            }
        }

        coverage.empty &= coverage.gap.is_none();
        let album = album_possible
            && !coverage.music
            && (evidence != AlbumEvidence::None
                || !node.findings.is_empty()
                || coverage.gap.is_some());

        if !retain && hold && coverage.busy && !self.retrying && node.member.stamp.is_some() {
            self.retries.push(Retry::Directory {
                observed,
                layout,
                artifact,
            });
            return Ok(DirectoryResult {
                coverage,
                node: None,
            });
        }

        if hold
            && !retain
            && node.member.stamp.is_some()
            && let Err(error) = self.verify_members(directory, &node).and_then(|()| {
                let current = self.bound_directory(&observed.path)?;
                ensure!(
                    current.ancestors == directory.ancestors,
                    changed(&observed.path)
                );
                observed.verify_open(&current)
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
            } else {
                for child in &mut node.children[prior_children..] {
                    child
                        .categories
                        .retain(|category| *category != OrphanLyrics);
                }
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
                });
            }
        } else if !hold
            && self.enabled(EmptyDirectory)
            && self.input.options.auto_clean.contains(&EmptyDirectory)
            && coverage.gap.is_none()
            && node.member.entry.selectable
        {
            dependencies.extend(
                node.children[prior_children..]
                    .iter()
                    .filter_map(|child| self.automatic_removal(child)),
            );
            if !dependencies.is_empty()
                && dependencies.len() == listing.children.len()
                && let Some(encoded) = &mut node.member.stamp
                && let Some(mut proof) = ScanProof::decode(encoded)
            {
                proof.dependencies = dependencies;
                *encoded = proof.encode();
                node.categories.push(EmptyDirectory);
            }
        }

        coverage.automatic_removal = self.automatic_removal(&node);

        if retain {
            Ok(DirectoryResult {
                coverage,
                node: Some(node),
            })
        } else {
            self.deliver(node)?;
            Ok(DirectoryResult {
                coverage,
                node: None,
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
            })
        } else {
            self.deliver(node)?;
            Ok(DirectoryResult {
                coverage,
                node: None,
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

    fn verify_members(&self, directory: &PinnedDirectory, node: &Node) -> Result<()> {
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
            if child.member.entry.kind == CleanupEntryKind::Directory {
                let child_dir = directory.open_child(name.as_ref())?;
                ensure!(
                    stamp(&fs::fstat(&child_dir)?) == exact_stamp(expected),
                    changed(path)
                );
                self.verify_members(&child_dir, child)?;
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

    fn retry(&mut self) -> Result<()> {
        self.retrying = true;
        for retry in std::mem::take(&mut self.retries) {
            (self.check_cancelled)()?;
            match retry {
                Retry::Directory {
                    observed,
                    layout,
                    artifact,
                } => {
                    let opened = self.bound_directory(&observed.path).and_then(|directory| {
                        observed.verify_open(&directory)?;
                        Ok(directory)
                    });
                    match opened {
                        Ok(directory) => {
                            self.directory(&directory, observed, layout, false, artifact, false)?;
                        }
                        Err(error) => {
                            self.unreadable(&observed, error, false)?;
                        }
                    }
                }
                Retry::File {
                    observed,
                    parent_stamp,
                    layout,
                    orphan_lyric,
                    artifact,
                } => {
                    let parent = parent_path(&observed.path);
                    let result = self.bound_directory(parent).and_then(|directory| {
                        ensure!(
                            stamp(&fs::fstat(&directory)?) == parent_stamp,
                            changed(parent)
                        );
                        observed.verify_named(&directory)?;
                        Ok(directory)
                    });
                    match result {
                        Ok(directory) => {
                            let outcome = self.file(
                                &directory,
                                &observed,
                                layout,
                                orphan_lyric,
                                false,
                                artifact,
                            )?;
                            let bound = self.bound_directory(parent).is_ok_and(|current| {
                                current.ancestors == directory.ancestors
                                    && fs::fstat(&current)
                                        .is_ok_and(|stat| stamp(&stat) == parent_stamp)
                            });
                            if bound {
                                self.deliver(outcome.node)?;
                            } else {
                                self.unreadable(&observed, changed(parent), false)?;
                            }
                        }
                        Err(error) => {
                            self.unreadable(&observed, error, false)?;
                        }
                    }
                }
            }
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
