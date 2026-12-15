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
            self.directory(selected, observed, layout, false, artifact)?;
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
        let directory = self.bound_directory(path)?;
        let observed = Observation::new(path.to_owned(), fs::fstat(&directory)?);
        let listing =
            DirectoryEntries::read(&directory, &observed, || self.check_listing_entry(path))?;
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
        let result = self.directory(directory, observed.clone(), layout, true, false)?;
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
            node.member.stamp.as_deref() == Some(selected.stamp.as_str()),
            changed(&selected.path)
        );
        node.findings = findings;
        node.categories = categories;
        node.status = NeedsConfirmation;
        node.suppress_descendants = true;
        Ok(Some(node))
    }
}
