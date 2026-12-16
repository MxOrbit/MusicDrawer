use std::fmt;

use super::*;

// Count both the first enumeration and its verification outside the selection.
const CONTEXT_ENTRY_LIMIT: usize = 4_096;

#[derive(Debug)]
pub(super) struct ContextLimit;

impl fmt::Display for ContextLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cleanup ancestor context exceeded the entry limit")
    }
}

impl std::error::Error for ContextLimit {}

pub(super) fn protection_finding(path: &str) -> CleanupFinding {
    CleanupFinding {
        kind: ProtectedDirectory,
        path: path.to_owned(),
        detail: None,
    }
}

pub(in crate::application::cleanup) fn protected_album_now(
    root: &std::path::Path,
    path: &str,
    recovery: &RecoveryEvidence,
    ignores: IgnorePath,
    own_workspace: Option<&str>,
    check_cancelled: impl Fn() -> Result<()>,
) -> Result<Option<String>> {
    let selected = parent_path(path);
    if selected.is_empty() {
        return Ok(None);
    }
    let bound = open_directory(root, selected)?;
    let mut scanner = Scanner {
        input: ScanInput {
            root: root.to_owned(),
            directory: selected.to_owned(),
            options: CleanupOptions {
                categories: vec![OrphanAlbumAttachments],
                ..CleanupOptions::default()
            },
            protected_dirs: Vec::new(),
            ignores,
            event_directories: None,
            busy_timeout: Duration::ZERO,
            active_files: None,
            live_activity: None,
            progress: None,
            recovery: recovery.clone(),
        },
        selected_ancestors: bound.ancestors,
        protected_roots: Vec::new(),
        selected_layout: false,
        context_remaining: Some(Cell::new(CONTEXT_ENTRY_LIMIT)),
        context_file: false,
        inherited_protection: None,
        own_workspace: own_workspace.map(str::to_owned),
        live_check: true,
        emit: |_| Ok(()),
        check_cancelled,
        busy_since: HashMap::new(),
        retries: Vec::new(),
        retrying: false,
    };
    let mut layout = Layout::Ordinary;
    for (end, _) in path.match_indices('/') {
        let directory = &path[..end];
        layout = layout.child(basename(directory));
        if layout.is_album_layout() {
            continue;
        }
        if let Some((pinned, observed)) = scanner.probe_ancestor(directory, layout)? {
            let inspected = scanner.directory(&pinned, observed, layout, true, false, false)?;
            let node = inspected.node.expect("retained album observation");
            if let Some(finding) = &inspected.coverage.gap
                && finding.kind == Busy
            {
                return Err(crate::infrastructure::filesystem::activity::MoveBusy::at(
                    &finding.path,
                ));
            }
            if inspected.coverage.gap.is_some() || node.suppress_descendants {
                return Ok(Some(directory.to_owned()));
            }
        }
    }
    Ok(None)
}

impl<Emit, Cancel> Scanner<Emit, Cancel>
where
    Emit: FnMut(CleanupRecord) -> Result<()>,
    Cancel: Fn() -> Result<()>,
{
    pub(super) fn scan_scope(
        &mut self,
        selected: &PinnedDirectory,
        observed: Observation,
        layout: Layout,
        artifact: bool,
    ) -> Result<()> {
        self.context_remaining = Some(Cell::new(CONTEXT_ENTRY_LIMIT));
        let context = self.scoped_album(&observed);
        self.context_remaining = None;
        self.busy_since
            .retain(|path, _| in_scope(&observed.path, path));
        if let Some(node) = context? {
            self.deliver(node)?;
        } else {
            if let Some(node) = self
                .directory(selected, observed, layout, false, artifact, false)?
                .node
            {
                self.deliver(node)?;
            }
        }
        Ok(())
    }

    pub(super) fn check_listing_entry(&self, path: &str) -> Result<()> {
        (self.check_cancelled)()?;
        if let Some(remaining) = &self.context_remaining
            && (self.live_check || !in_scope(&self.input.directory, path))
        {
            remaining.set(remaining.get().checked_sub(1).ok_or(ContextLimit)?);
        }
        Ok(())
    }

    fn scoped_album(&mut self, selected: &Observation) -> Result<Option<Node>> {
        let mut layout = Layout::Ordinary;
        // The library root cannot represent an album. Consider outer ancestors
        // first because a protected outer group absorbs nested groups.
        for (index, _) in selected.path.match_indices('/') {
            let path = &selected.path[..index];
            layout = layout.child(basename(path));
            if layout.is_album_layout() {
                continue;
            }
            let result = match self.probe_ancestor(path, layout) {
                Ok(None) => continue,
                Ok(Some((directory, observed))) => {
                    self.observe_ancestor(&directory, observed, layout, selected)
                }
                Err(error) => Err(error),
            };
            match result {
                // The held tree already includes all remaining ancestors.
                Ok(scoped) => return Ok(scoped),
                Err(_) => {
                    (self.check_cancelled)()?;
                    self.inherited_protection = Some(path.to_owned());
                    return Ok(None);
                }
            }
        }
        Ok(None)
    }

    fn probe_ancestor(
        &self,
        path: &str,
        layout: Layout,
    ) -> Result<Option<(PinnedDirectory, Observation)>> {
        (self.check_cancelled)()?;
        if self.input.ignores_directory(path) {
            return Ok(None);
        }
        let directory = self.bound_directory(path)?;
        let observed = Observation::directory(path.to_owned(), &directory)?;
        let listing = DirectoryEntries::read(
            &directory,
            &observed,
            || self.check_listing_entry(path),
            || {},
        )?;
        let current = self.bound_directory(path)?;
        ensure!(current.ancestors == directory.ancestors, changed(path));
        verify_directory(&current, &observed, &listing.names, || {
            self.check_listing_entry(path)
        })?;
        ensure!(listing.findings.is_empty(), "incomplete ancestor listing");
        if !listing
            .children
            .iter()
            .any(|entry| files::possible_album_member(entry, layout))
        {
            return Ok(None);
        }
        if let Some(audio) = listing.children.iter().find(|entry| entry.is_audio_file()) {
            audio.verify_named(&current)?;
            return Ok(None);
        }
        Ok(Some((current, observed)))
    }

    fn observe_ancestor(
        &mut self,
        directory: &PinnedDirectory,
        observed: Observation,
        layout: Layout,
        selected: &Observation,
    ) -> Result<Option<Node>> {
        let result = self.directory(directory, observed.clone(), layout, true, false, false)?;
        ensure!(
            !result.coverage.busy && result.coverage.gap.is_none(),
            "incomplete ancestor coverage"
        );
        let mut node = result.node.expect("retained ancestor");
        self.verify_members(directory, &node)?;
        let current = self.bound_directory(&observed.path)?;
        ensure!(
            current.ancestors == directory.ancestors,
            changed(&observed.path)
        );
        observed.verify_open(&current)?;
        selected.verify_open(self.bound_directory(&selected.path)?)?;

        let mut protection = None;
        while node.member.entry.path != selected.path {
            let path = &node.member.entry.path;
            if protection.is_none() && node.suppress_descendants {
                ensure!(node.status != ScanIssue, "incomplete ancestor coverage");
                node.findings
                    .retain(|finding| in_scope(&selected.path, &finding.path));
                node.findings.push(protection_finding(path));
                node.categories
                    .retain(|category| *category == OrphanAlbumAttachments);
                protection = Some((node.findings, node.categories));
            }
            node = node
                .children
                .into_iter()
                .find(|child| in_scope(&child.member.entry.path, &selected.path))
                .with_context(|| changed(&selected.path))?;
        }
        let Some((findings, categories)) = protection else {
            return Ok(None);
        };
        ensure!(
            node.member.stamp.as_deref().map(exact_stamp) == Some(selected.stamp.as_str()),
            changed(&selected.path)
        );
        node.findings = findings;
        node.categories = categories;
        node.status = NeedsConfirmation;
        node.suppress_descendants = true;
        Ok(Some(node))
    }
}
