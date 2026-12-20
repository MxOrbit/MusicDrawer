mod links;
mod pending;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::{
    application::{Application, Operation, queue::RecoveryConflict},
    domain::{
        admission::{Scope, normalized_path},
        jobs::{JobKind, JobStatus},
    },
    infrastructure::{
        filesystem::{
            album_copy::{CopyProof, CopyStageReceipt},
            attachments::is_rescue_workspace_name,
            links as disk_links,
        },
        monitor::is_staging_path,
        storage::Store,
    },
};

pub(super) use links::{LinkObservation, LinkTarget, observe_link};
pub(super) use links::{inspect_link, inspect_staged_link};

pub(super) fn is_private_staging_path(path: &str) -> bool {
    is_staging_path(path) || path.split('/').any(is_rescue_workspace_name)
}

pub(crate) fn add_publication_recovery_scope(scope: &mut Scope, kind: &str, payload: &str) {
    let mut paths = ProtectedPaths::default();
    let result = if kind == "archive_disposition" {
        pending::disposition(&mut paths, payload)
    } else {
        protect_file_intent(&mut paths, kind, payload)
    };
    if let Err(error) = result {
        tracing::debug!(%kind, %error, "retaining recorded paths for an unreadable recovery journal");
    }
    for path in paths.files {
        scope.add_cleanup_path(&path.to_string_lossy(), false);
    }
    for path in paths.trees {
        scope.add_cleanup_path(&path.to_string_lossy(), true);
    }
}

fn protect_file_intent(paths: &mut ProtectedPaths, kind: &str, payload: &str) -> Result<()> {
    let kind = match kind {
        "archive_music" => JobKind::ArchiveMusic,
        "tag" => JobKind::Tag,
        "refine" => JobKind::Refine,
        _ => anyhow::bail!("Unknown recovery operation {kind:?}"),
    };
    match Operation::restore(kind, payload)? {
        Operation::Links { album_links } => {
            for path in album_links.affected_paths() {
                paths.file(&path);
            }
            if let Some(stage) = album_links.recovery_stage() {
                paths.tree(&stage);
            }
        }
        Operation::Group(plan) => {
            for path in plan
                .affected_paths()
                .into_iter()
                .chain(plan.recovery_stages())
            {
                paths.file(&path);
            }
        }
        Operation::Tag(intent) => {
            paths.file(intent.source_path());
            paths.file(&intent.recovery_stage()?);
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
pub(super) struct RecoveryEvidence {
    protected: ProtectedPaths,
    managed: HashMap<String, disk_links::Receipt>,
    stages: HashMap<String, CopyStageReceipt>,
}

impl RecoveryEvidence {
    pub(super) async fn load(app: &Application, scope: &str) -> Result<Self> {
        Self::load_except(app, scope, None, false).await
    }

    pub(super) async fn load_for_execution(
        app: &Application,
        scope: &str,
        operation: &str,
        library_delete: bool,
    ) -> Result<Self> {
        Self::load_except(app, scope, Some(operation), library_delete).await
    }

    // Direct targets need recovery fences, without archive artifact or
    // album-wide link recognition during execution revalidation.
    pub(super) async fn for_direct_targets(
        app: &Application,
        operation: &str,
        library_delete: bool,
    ) -> Result<Self> {
        let key = app.inventory_root_key()?;
        let mut protected =
            Self::load_protection(app, key, Some(operation), library_delete).await?;
        protected.follow_managed_aliases(&app.store, key).await?;
        Ok(Self {
            protected,
            ..Self::default()
        })
    }

    async fn load_protection(
        app: &Application,
        key: &str,
        operation: Option<&str>,
        library_delete: bool,
    ) -> Result<ProtectedPaths> {
        let mut protected = ProtectedPaths::default();
        let protection = &mut protected;
        for (owner, path, payload) in app.store.cleanup_checkpoints(key, operation).await? {
            match super::execute::recovery_paths(&payload) {
                Ok(paths) if !paths.is_empty() => {
                    for path in paths {
                        protection.tree(&path);
                    }
                }
                Ok(_) => protection.tree(&path),
                Err(error) => {
                    protection.tree(&path);
                    tracing::warn!(operation = %owner, %path, %error, "could not read cleanup checkpoint");
                }
            }
        }
        for entry in app.store.admission_for_cleanup_revalidation().await? {
            // The deletion worker holds target leases. Pending file intents
            // below still protect interrupted and unpublished writes.
            if library_delete && entry.job.kind == JobKind::Tag {
                continue;
            }
            if entry.job.status != JobStatus::Running
                || entry.root_key != key
                || (entry.deletion.is_none()
                    && !matches!(
                        entry.job.kind,
                        JobKind::ArchiveMusic | JobKind::Tag | JobKind::Refine
                    ))
            {
                continue;
            }
            if let Some(paths) = &entry.paths {
                for path in paths {
                    protection.file(path);
                }
            } else {
                protection.tree(&entry.job.directory);
            }
            for path in &entry.extra_paths {
                protection.file(path);
            }
            for folder in &entry.companion_folders {
                protection.tree(folder);
            }
            if let Some(archive) = &entry.job.archive_music {
                for folder in archive.target_directories() {
                    protection.tree(folder);
                }
            }
        }

        let work = app.store.cleanup_pending_work(key).await?;
        for row in work.files {
            protection.file(&row.path);
            for path in [row.source, row.target].into_iter().flatten() {
                protection.file(&path);
            }
            if let Err(error) = protect_file_intent(protection, &row.kind, &row.payload) {
                tracing::warn!(path = %row.path, %error, "could not read file intent");
            }
        }
        for (target, payload) in work.copies {
            protection.file(&target);
            let copy: CopyProof = serde_json::from_str(&payload)
                .with_context(|| format!("Read pending copy at {target:?}"))?;
            for path in copy.recovery_lyrics(&target) {
                protection.file(&path);
            }
            for stage in copy.stages {
                protection.tree(stage.directory());
            }
        }
        for (kind, source, payload) in work.attachments {
            pending::attachment(protection, &kind, &source, &payload)
                .with_context(|| format!("Read pending attachment work at {source:?}"))?;
        }
        for payload in work.dispositions {
            pending::disposition(protection, &payload)
                .context("Read pending archive disposition")?;
        }
        for payload in work.deletions {
            pending::deletion(protection, &payload).context("Read pending duplicate deletion")?;
        }
        Ok(protected)
    }

    async fn load_except(
        app: &Application,
        scope: &str,
        operation: Option<&str>,
        library_delete: bool,
    ) -> Result<Self> {
        let key = app.inventory_root_key()?;
        let mut evidence = Self {
            protected: Self::load_protection(app, key, operation, library_delete).await?,
            ..Self::default()
        };
        let protection = &mut evidence.protected;
        let mut after = String::new();
        loop {
            let page = app
                .store
                .managed_links_in_scope(key, scope, &after, 256)
                .await?;
            let Some(last) = page.last() else { break };
            after.clone_from(&last.link_path);
            for row in page {
                if !Path::new(&row.link_path).starts_with(scope) {
                    continue;
                }
                if protection.contains(&row.target_path) {
                    protection.file(&row.link_path);
                }
                if let Some(receipt) = row.proven_receipt() {
                    evidence.managed.insert(row.link_path, receipt);
                }
            }
        }

        #[derive(Deserialize)]
        struct VerifiedCopy {
            copy: CopyProof,
        }
        // The verified output and its stage are siblings. A scan scoped
        // directly inside a stage still needs the sibling output's receipt.
        for (source, target, payload) in app.store.cleanup_copy_receipts(key, scope).await? {
            if protection.contains(&source) || protection.contains(&target) {
                continue;
            }
            let Ok(VerifiedCopy { copy }) = serde_json::from_str(&payload) else {
                continue;
            };
            if copy.acknowledged_lyrics.is_none() {
                continue;
            }
            for stage in copy.stages {
                let path = Path::new(stage.directory());
                if path.starts_with(scope)
                    && path.parent() == Path::new(&target).parent()
                    && !protection.contains(stage.directory())
                    && !stage.slot_paths().any(|path| protection.contains(&path))
                {
                    evidence.stages.insert(stage.directory().to_owned(), stage);
                }
            }
        }
        Ok(evidence)
    }

    pub(super) fn protect_recovery_paths(&mut self, scopes: &[(RecoveryConflict, Scope)]) {
        for (_, scope) in scopes {
            for path in scope.file_paths() {
                self.protected.tree(path);
            }
        }
    }

    pub(super) fn protects(&self, path: &str) -> bool {
        self.protected.contains(path)
    }

    pub(super) fn protects_directory(&self, path: &str) -> bool {
        let normalized = normalized_path(path);
        self.protects(path)
            || self
                .protected
                .files
                .iter()
                .chain(&self.protected.trees)
                .any(|pending| pending.starts_with(&normalized))
    }

    pub(super) fn managed(&self, root: &Path, path: &str) -> bool {
        self.managed
            .get(path)
            .is_some_and(|receipt| disk_links::owns_alias(root, receipt).unwrap_or(false))
    }

    pub(super) fn artifact(&self, root: &Path, path: &str) -> bool {
        let stage = self.stages.get(path).or_else(|| {
            let (parent, _) = path.rsplit_once('/')?;
            self.stages.get(parent)
        });
        !self.protects(path)
            && stage.is_some_and(|stage| stage.matches(root, path).unwrap_or(false))
    }
}

#[derive(Clone, Default)]
struct ProtectedPaths {
    files: HashSet<PathBuf>,
    trees: HashSet<PathBuf>,
}

impl ProtectedPaths {
    async fn follow_managed_aliases(&mut self, store: &Store, key: &str) -> Result<()> {
        if (self.files.is_empty() && self.trees.is_empty()) || self.trees.contains(Path::new("")) {
            return Ok(());
        }
        // Use the same normalized path comparisons as normal revalidation.
        // Only the link endpoints are needed to propagate protection.
        for (link, target) in store.cleanup_link_protection_edges(key).await? {
            if self.contains(&target) {
                self.file(&link);
            }
        }
        Ok(())
    }

    fn file(&mut self, path: &str) {
        if relative(path) {
            self.files.insert(normalized_path(path));
        }
    }

    fn tree(&mut self, path: &str) {
        if path.is_empty() || relative(path) {
            self.trees.insert(normalized_path(path));
        }
    }

    fn link_stage(&mut self, slot: &str) {
        if let Some((directory, _)) = slot.rsplit_once('/') {
            self.tree(directory);
        }
    }

    fn contains(&self, path: &str) -> bool {
        let path = normalized_path(path);
        self.files.contains(&path)
            || path
                .ancestors()
                .any(|ancestor| self.trees.contains(ancestor))
    }
}

fn relative(path: &str) -> bool {
    path.split('/')
        .all(|part| !part.is_empty() && !matches!(part, "." | "..") && !part.contains(['\\', '\0']))
}
