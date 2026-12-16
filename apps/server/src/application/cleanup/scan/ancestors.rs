use std::fmt;

use super::*;
use crate::{application::queue::check_cancelled, infrastructure::filesystem::activity::MoveBusy};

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

pub(in crate::application::cleanup) struct AlbumScope {
    pub directory: String,
    pub event_directories: Option<(FileScope, IgnorePath)>,
    pub confirmed: Option<AlbumProtection>,
}

#[derive(PartialEq)]
pub(in crate::application::cleanup) struct AlbumProtection {
    pub path: String,
    pub digest: String,
}

struct ScopedGroup {
    node: Node,
    protection: AlbumProtection,
}

fn ancestor_digest(node: &Node, scope: &str) -> Result<String> {
    let mut digest = blake3::Hasher::new();
    let mut pending = vec![node];
    while let Some(entry) = pending.pop() {
        if entry.member.entry.path == scope {
            continue;
        }
        let member = &entry.member;
        let proof = member.stamp.as_deref().context("missing ancestor proof")?;
        let evidence = (&member.entry.path, proof, &member.entry.link);
        serde_json::to_writer(&mut digest, &evidence)?;
        pending.extend(&entry.children);
    }
    Ok(digest.finalize().to_hex().to_string())
}

pub(in crate::application::cleanup) fn protected_album_now(
    root: &std::path::Path,
    scope: &AlbumScope,
    path: &str,
    recovery: &RecoveryEvidence,
    ignores: IgnorePath,
    own_workspace: Option<&str>,
) -> Result<Option<String>> {
    if parent_path(path).is_empty() {
        return Ok(None);
    }
    let bound = open_directory(root, &scope.directory)?;
    let mut scanner = Scanner {
        input: ScanInput {
            root: root.to_owned(),
            directory: scope.directory.clone(),
            options: CleanupOptions {
                categories: vec![OrphanAlbumAttachments],
                ..CleanupOptions::default()
            },
            protected_dirs: Vec::new(),
            ignores,
            event_directories: scope.event_directories.clone(),
            busy_timeout: Duration::ZERO,
            active_files: None,
            live_activity: None,
            progress: None,
            recovery: recovery.clone(),
        },
        selected_ancestors: bound.ancestors.clone(),
        protected_roots: Vec::new(),
        context_remaining: Some(Cell::new(CONTEXT_ENTRY_LIMIT)),
        context_file: false,
        inherited_protection: None,
        own_workspace: own_workspace.map(str::to_owned),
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
        match scanner.inspect_ancestor(directory, layout) {
            Ok(None) => continue,
            Ok(Some(node)) => {
                if let Some(expected) = &scope.confirmed {
                    let selected = Observation::directory(scope.directory.clone(), &bound)?;
                    return match scanner.scoped_group(node, &selected) {
                        Ok(Some(group)) if &group.protection == expected => Ok(None),
                        Ok(Some(group)) => Ok(Some(group.protection.path)),
                        _ => Ok(Some(expected.path.clone())),
                    };
                }
                if node.suppress_descendants {
                    return Ok(Some(directory.to_owned()));
                }
            }
            Err(error) if error.is::<MoveBusy>() => return Err(error),
            Err(_) => {
                (scanner.check_cancelled)()?;
                return Ok(Some(directory.to_owned()));
            }
        }
    }
    Ok(scope
        .confirmed
        .as_ref()
        .map(|expected| expected.path.clone()))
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
        if let Some(mut group) = context? {
            let mut members = group.node.take_members();
            for member in &mut members {
                (self.check_cancelled)()?;
                if let Some(stamp) = &mut member.stamp {
                    let mut proof = ScanProof::decode(stamp).context("invalid member proof")?;
                    proof.ancestor_digest = Some(group.protection.digest.clone());
                    *stamp = proof.encode();
                }
            }
            self.send(group.node.record(members))?;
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
            && !in_scope(&self.input.directory, path)
        {
            remaining.set(remaining.get().checked_sub(1).ok_or(ContextLimit)?);
        }
        Ok(())
    }

    fn scoped_album(&mut self, selected: &Observation) -> Result<Option<ScopedGroup>> {
        let mut layout = Layout::Ordinary;
        // The library root cannot represent an album. Consider outer ancestors
        // first because a protected outer group absorbs nested groups.
        for (index, _) in selected.path.match_indices('/') {
            let path = &selected.path[..index];
            layout = layout.child(basename(path));
            if layout.is_album_layout() {
                continue;
            }
            let result = match self.inspect_ancestor(path, layout) {
                Ok(None) => continue,
                Ok(Some(node)) => self.scoped_group(node, selected),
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

    fn inspect_ancestor(&mut self, path: &str, layout: Layout) -> Result<Option<Node>> {
        (self.check_cancelled)()?;
        ensure!(!self.input.ignores_directory(path), "excluded ancestor");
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
        if let Err(error) = verify_directory(&current, &observed, &listing.names, || {
            self.check_listing_entry(path)
        }) {
            (self.check_cancelled)()?;
            if !error.is::<ContextLimit>() && stamp(&fs::fstat(&current)?) != observed.stamp {
                return Err(MoveBusy::at(path));
            }
            return Err(error);
        }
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
        drop(listing);
        let result = self.directory(&current, observed.clone(), layout, true, false, false)?;
        if let Some(finding) = &result.coverage.gap
            && finding.kind == Busy
        {
            return Err(MoveBusy::at(&finding.path));
        }
        ensure!(
            !result.coverage.busy && result.coverage.gap.is_none(),
            "incomplete ancestor coverage"
        );
        let node = result.node.expect("retained ancestor");
        self.verify_members(&directory, &node)?;
        let current = self.bound_directory(&observed.path)?;
        ensure!(
            current.ancestors == directory.ancestors,
            changed(&observed.path)
        );
        observed.verify_open(&current)?;
        Ok(Some(node))
    }

    fn scoped_group(&self, mut node: Node, selected: &Observation) -> Result<Option<ScopedGroup>> {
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
                let ancestor = AlbumProtection {
                    path: path.clone(),
                    digest: ancestor_digest(&node, &selected.path)?,
                };
                protection = Some((node.findings, node.categories, ancestor));
            }
            node = node
                .children
                .into_iter()
                .find(|child| in_scope(&child.member.entry.path, &selected.path))
                .with_context(|| changed(&selected.path))?;
        }
        let Some((findings, categories, ancestor)) = protection else {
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
        Ok(Some(ScopedGroup {
            node,
            protection: ancestor,
        }))
    }
}
