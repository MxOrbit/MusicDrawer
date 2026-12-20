use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Result, ensure};
use rustix::{
    fs::{self, Dir, FileType, Stat},
    io::Errno,
};

use super::{Rejected, checked_link_at, parent_path, read_entry, stage::Effect};
use crate::{
    application::{
        cleanup::{
            recovery::{RecoveryEvidence, is_private_staging_path},
            scan::{self, CleanupDependency, IgnorePath, LibraryMount, ScanProof},
        },
        queue::check_cancelled,
    },
    domain::{
        admission::normalized_path,
        cleanup::{
            CleanupCategory::{self, *},
            CleanupEntryKind, CleanupFindingKind, CleanupMember, CleanupOutcome,
            CleanupReason::*,
            CleanupStatus, CleanupTrigger, CleanupWork,
        },
        jobs::Job,
        music_unit::{is_lyric, stem, stem_key},
    },
    infrastructure::{
        audio::{is_music, open_regular_file},
        discovery::{in_scope, physical_identity, valid_segment},
        filesystem::{
            FileIdentity, PinnedDirectory,
            activity::{GuardResult, MoveBusy, try_guard},
            cleanup::stamp,
            lyrics, open_directory, open_parent,
        },
    },
};

pub(super) struct Member {
    pub snapshot: CleanupMember,
    pub proof: ScanProof,
}

impl Member {
    pub fn path(&self) -> &str {
        &self.snapshot.entry.path
    }

    pub fn check_library_lyrics(&self, parent: &PinnedDirectory) -> Result<()> {
        let Some(expected) = &self.proof.library_lyrics else {
            return Ok(());
        };
        let path = self.path();
        let name = path.rsplit('/').next().expect("validated file name");
        let observed = stamp(&fs::fstat(parent)?);
        let mut names = lyrics::observed_names(parent, name)?;
        names.sort_unstable();
        ensure!(
            names == *expected && stamp(&fs::fstat(parent)?) == observed,
            Rejected::new(NewContents, path)
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Validation<'a> {
    pub root: &'a Path,
    pub evidence: &'a RecoveryEvidence,
    pub protected_dirs: &'a [PathBuf],
    pub ignores: &'a IgnorePath,
    pub effects: &'a [Effect],
    pub workspace: Option<&'a str>,
    pub staged: Option<&'a str>,
    pub check_locks: bool,
    pub now: i64,
}

pub(super) struct Plan {
    members: BTreeMap<String, Member>,
    present_at_start: BTreeSet<String>,
    pub paths: Vec<String>,
    pub edit: bool,
    pub dependencies: Vec<CleanupDependency>,
    artifact: bool,
    scope: scan::AlbumScope,
    group: Option<String>,
    categories: Vec<CleanupCategory>,
    trigger: CleanupTrigger,
    force: bool,
    grace_ms: i64,
    library_delete: bool,
}

impl Plan {
    pub fn build(
        scope: &str,
        target: CleanupWork,
        job: &Job,
        trigger: CleanupTrigger,
        library_delete: bool,
    ) -> Result<Self> {
        let options = job.cleanup_scan.as_ref();
        let selected = target.entry.entry.path.clone();
        let candidate = &target.candidate;
        let automatic = trigger == CleanupTrigger::Automatic;
        ensure!(
            !library_delete || !automatic,
            Rejected::new(Protected, &selected)
        );
        let selected_member = target.target.member_id.is_some();
        let force = !automatic
            || options.is_some_and(|options| {
                options.force_invalid_symlinks && options.auto_clean.contains(&InvalidSymlink)
            });
        let forced = force
            && automatic
            && candidate.categories.contains(&InvalidSymlink)
            && matches!(candidate.findings.as_slice(), [finding]
                if finding.kind == crate::domain::cleanup::CleanupFindingKind::TargetParentMissing
                    && finding.path == selected);
        let is_dir = target.entry.entry.kind == CleanupEntryKind::Directory;
        let reason = if automatic && candidate.status == CleanupStatus::ScanIssue
            || !target.entry.entry.selectable
            || is_dir && candidate.status == CleanupStatus::ScanIssue
        {
            Some(Protected)
        } else if automatic && candidate.status == CleanupStatus::NeedsConfirmation && !forced {
            Some(if candidate.categories.contains(&InvalidSymlink) {
                LinkParentMissing
            } else {
                Protected
            })
        } else {
            None
        };
        if let Some(reason) = reason {
            return Err(Rejected::new(reason, &selected).into());
        }

        ensure!(
            valid_path(&selected) && in_scope(scope, &selected),
            Rejected::new(Protected, &selected)
        );
        let categories: Vec<_> = candidate
            .categories
            .iter()
            .copied()
            .filter(|category| {
                !automatic || options.is_some_and(|options| options.auto_clean.contains(category))
            })
            .collect();
        ensure!(
            !automatic || !categories.is_empty(),
            Rejected::new(Protected, &selected)
        );
        let edit = !library_delete && !selected_member && categories.contains(&EmptyEmbeddedLyrics);
        let artifact = !library_delete && candidate.categories.contains(&TemporaryArtifact);
        let group = if candidate.entry.kind == CleanupEntryKind::Directory
            && candidate.status != CleanupStatus::ScanIssue
        {
            Some(if selected_member {
                candidate.entry.path.clone()
            } else {
                selected.clone()
            })
        } else {
            None
        };

        let mut snapshots = if group.is_some() {
            target.members
        } else {
            Vec::new()
        };
        snapshots.retain(|member| member.entry.path != selected);
        snapshots.push(target.entry);
        let mut members = BTreeMap::new();
        let mut present_at_start = BTreeSet::new();
        let mut paths = Vec::new();
        for member in snapshots {
            let path = &member.entry.path;
            ensure!(
                valid_path(path)
                    && in_scope(scope, path)
                    && group.as_ref().is_none_or(|root| in_scope(root, path)),
                Rejected::new(Protected, path)
            );
            let proof = member
                .stamp
                .as_deref()
                .and_then(ScanProof::decode)
                .ok_or_else(|| Rejected::new(Protected, path))?;
            let removed = path != &selected
                && member
                    .entry
                    .result
                    .as_ref()
                    .is_some_and(|result| result.outcome == CleanupOutcome::Cleaned);
            if !removed {
                present_at_start.insert(path.clone());
                if path == &selected || !library_delete && is_dir && in_scope(&selected, path) {
                    ensure!(
                        member.entry.selectable && member.entry.kind != CleanupEntryKind::Other,
                        Rejected::new(Protected, path)
                    );
                    if library_delete {
                        match member.entry.kind {
                            CleanupEntryKind::File if is_music(Path::new(path)) => {
                                ensure!(
                                    proof.inventory.is_some() && proof.library_lyrics.is_some(),
                                    Rejected::new(Protected, path)
                                );
                            }
                            CleanupEntryKind::Symlink => {
                                ensure!(
                                    member.entry.link.as_ref().is_some_and(|link| link.managed)
                                        && proof.library_alias.as_ref().is_some_and(|alias| {
                                            alias.link_path == *path
                                                && alias.proven_receipt().is_some()
                                        }),
                                    Rejected::new(Protected, path)
                                );
                            }
                            _ => {}
                        }
                    }
                    paths.push(path.clone());
                }
            }
            let unique = members
                .insert(
                    path.clone(),
                    Member {
                        snapshot: member,
                        proof,
                    },
                )
                .is_none();
            ensure!(unique, Rejected::new(Protected, &selected));
        }
        if group.is_some() {
            let count = members.len().saturating_sub(usize::from(!selected_member));
            ensure!(
                i64::try_from(count).ok() == Some(candidate.member_count),
                Rejected::new(Protected, &selected)
            );
        }
        paths.sort_unstable_by(|left, right| {
            right
                .matches('/')
                .count()
                .cmp(&left.matches('/').count())
                .then_with(|| left.cmp(right))
        });
        let proof = &members[&selected].proof;
        let dependencies = proof.dependencies.clone();
        let mut confirmed = None;
        if !library_delete
            && !automatic
            && selected_member
            && candidate.status == CleanupStatus::NeedsConfirmation
            && group.as_deref() == Some(scope)
            && let Some(finding) = candidate.findings.iter().find(|finding| {
                finding.kind == CleanupFindingKind::ProtectedDirectory
                    && finding.path != scope
                    && in_scope(&finding.path, scope)
            })
        {
            let digest = proof
                .ancestor_digest
                .as_ref()
                .filter(|_| finding.detail.is_none())
                .ok_or_else(|| Rejected::new(Protected, &finding.path))?;
            confirmed = Some(scan::AlbumProtection {
                path: finding.path.clone(),
                digest: digest.clone(),
            });
        }
        Ok(Self {
            members,
            present_at_start,
            paths,
            edit,
            dependencies,
            artifact,
            scope: scan::AlbumScope {
                directory: scope.to_owned(),
                event_directories: job.event_scope().map(|scope| {
                    let filter: IgnorePath = Arc::new(job.automation_directory_ignore());
                    (scope, filter)
                }),
                confirmed,
            },
            group,
            categories,
            trigger,
            force,
            grace_ms: options.map_or(0, |options| options.grace_ms()),
            library_delete,
        })
    }

    pub fn get(&self, path: &str) -> &Member {
        &self.members[path]
    }

    pub(super) fn plain_root_empty_directory(&self) -> bool {
        self.trigger == CleanupTrigger::Automatic
            && self.scope.directory.is_empty()
            && self.categories == [EmptyDirectory]
            && self.dependencies.is_empty()
            && !self.artifact
            && self.members.len() == 1
            && matches!(self.paths.as_slice(), [path] if !path.contains('/') && self.group.as_ref() == Some(path)
                && !is_private_staging_path(path))
    }

    pub(super) fn standalone_library_file(&self) -> bool {
        self.library_delete
            && self.group.is_none()
            && matches!(self.paths.as_slice(), [path] if self.get(path).snapshot.entry.kind == CleanupEntryKind::File)
    }

    pub fn invalid_direct(&self) -> bool {
        !self.library_delete && self.group.is_none() && self.categories.contains(&InvalidSymlink)
    }

    pub fn force_link(&self) -> bool {
        self.force
    }

    pub fn validate(&self, validation: Validation<'_>) -> Result<()> {
        let Validation {
            root,
            evidence,
            protected_dirs,
            ignores,
            effects,
            workspace,
            staged,
            check_locks,
            now,
        } = validation;
        if let Some(path) = self.paths.iter().find(|path| ignores(path)) {
            return Err(Rejected::new(Protected, path).into());
        }
        let performed: BTreeSet<_> = effects.iter().map(|effect| effect.path.as_str()).collect();
        let present = |path: &str| {
            self.present_at_start.contains(path)
                && !performed.contains(path)
                && staged != Some(path)
        };
        let removed_links: Vec<_> = self
            .members
            .iter()
            .filter_map(|(path, member)| {
                (!self.present_at_start.contains(path)
                    && member.snapshot.entry.kind == CleanupEntryKind::File)
                    .then_some(&member.proof.version.identity)
            })
            .chain(
                effects
                    .iter()
                    .filter(|effect| effect.replacement.is_none())
                    .map(|effect| &effect.old),
            )
            .collect();
        let staged_version = staged.map(|path| &self.members[path].proof.version);
        let artifact_checked = self.artifact
            && (workspace.is_some()
                || !effects.is_empty()
                || self.present_at_start.len() < self.members.len());
        let mount = self
            .library_delete
            .then(|| LibraryMount::open(root))
            .transpose()?;

        if let Some(group) = &self.group {
            if !self.members.contains_key(group) {
                self.check_names(root, group, workspace, &present)?;
            }
            for (path, member) in &self.members {
                if present(path) && member.snapshot.entry.kind == CleanupEntryKind::Directory {
                    self.check_names(root, path, workspace, &present)?;
                }
            }
        }

        for (path, member) in &self.members {
            if !present(path) {
                continue;
            }
            check_cancelled()?;
            let directory = member.snapshot.entry.kind == CleanupEntryKind::Directory;
            let (parent, name) =
                open_parent(root, path).map_err(|error| path_error(error, path))?;
            ensure!(
                parent.ancestors == member.proof.parents,
                Rejected::new(Changed, path)
            );
            let stat = read_entry(&parent, name)?.ok_or_else(|| Rejected::new(Missing, path))?;
            if let Some(mount) = &mount {
                ensure!(
                    mount.contains(&parent, name, Some(&stat))?,
                    Rejected::new(Protected, path)
                );
            }
            let version = &member.proof.version;
            let changed_by_members = if directory {
                !member.proof.dependencies.is_empty()
                    || self
                        .members
                        .keys()
                        .any(|child| parent_path(child) == path && !present(child))
                    || workspace.is_some_and(|workspace| parent_path(workspace) == path)
            } else {
                false
            };
            let removed_hardlinks = if member.snapshot.entry.kind == CleanupEntryKind::File {
                removed_links
                    .iter()
                    .filter(|identity| **identity == &version.identity)
                    .count() as u64
            } else {
                0
            };
            let renamed_hardlink =
                staged_version.is_some_and(|staged| staged.identity == version.identity);
            let identity_matches = stamp(&stat) == version.exact
                || directory
                    && changed_by_members
                    && scan::EntryIdentity::of(&stat) == version.identity
                || (removed_hardlinks != 0 || renamed_hardlink)
                    && version.matches(&stat, version.links.saturating_sub(removed_hardlinks));
            ensure!(identity_matches, Rejected::new(Changed, path));
            let selected = self.paths.iter().any(|candidate| candidate == path);
            if selected {
                self.protect(
                    path,
                    &stat,
                    root,
                    protected_dirs,
                    evidence,
                    artifact_checked,
                )?;
                if self.library_delete
                    && member.snapshot.entry.kind == CleanupEntryKind::File
                    && is_music(Path::new(path))
                {
                    let inventory = member.proof.inventory.as_ref().expect("verified audio");
                    let file = open_regular_file(&parent, name)
                        .map_err(|error| path_error(error, path))?;
                    ensure!(
                        stamp(&fs::fstat(&file)?) == stamp(&stat)
                            && physical_identity(&file, &FileIdentity::from_file(&file)?)?
                                == inventory.identity,
                        Rejected::new(Changed, path)
                    );
                    member.check_library_lyrics(&parent)?;
                }
                if self.trigger == CleanupTrigger::Automatic && self.grace_ms > 0 {
                    let changed =
                        if changed_by_members || removed_hardlinks != 0 || renamed_hardlink {
                            version.changed_at
                        } else {
                            scan::EntryVersion::of(&stat).changed_at
                        };
                    ensure!(
                        now.saturating_sub(changed) >= self.grace_ms,
                        Rejected::new(GracePeriod, path)
                    );
                }
                if check_locks && member.snapshot.entry.kind == CleanupEntryKind::File {
                    match try_guard(root, path, None)? {
                        GuardResult::Ready(guard)
                            if stamp(&fs::fstat(guard.file())?) == stamp(&stat) => {}
                        GuardResult::Busy => return Err(MoveBusy::at(path)),
                        _ => return Err(Rejected::new(Changed, path).into()),
                    }
                }
            }
            if member.snapshot.entry.kind == CleanupEntryKind::Symlink
                && (!self.library_delete || member.snapshot.entry.selectable)
            {
                checked_link_at(
                    root,
                    &parent,
                    None,
                    member,
                    evidence,
                    self.invalid_direct(),
                    self.force,
                )?;
            }
        }
        if self.group.is_none()
            && staged.is_none()
            && self.categories.contains(&OrphanLyrics)
            && (self.library_delete
                || self
                    .categories
                    .iter()
                    .all(|category| *category == OrphanLyrics))
        {
            self.check_orphan(root, &self.paths[0], None, evidence, ignores)?;
        }
        if !self.library_delete
            && !self.edit
            && let Some(album) = scan::protected_album_now(
                root,
                &self.scope,
                self.group.as_deref().unwrap_or(&self.paths[0]),
                evidence,
                ignores.clone(),
                workspace,
            )?
        {
            return Err(Rejected::new(Protected, &album).into());
        }
        Ok(())
    }

    fn protect(
        &self,
        path: &str,
        stat: &Stat,
        root: &Path,
        protected_dirs: &[PathBuf],
        evidence: &RecoveryEvidence,
        artifact_checked: bool,
    ) -> Result<()> {
        let kind = FileType::from_raw_mode(stat.st_mode);
        self.protect_scope(path, kind == FileType::Directory, protected_dirs, evidence)?;
        if is_private_staging_path(path) && !artifact_checked {
            ensure!(
                evidence.artifact(root, path),
                Rejected::new(Protected, path)
            );
        }
        if kind == FileType::RegularFile && is_music(Path::new(path)) {
            ensure!(
                self.library_delete
                    || self.edit
                    || is_private_staging_path(path)
                        && (artifact_checked || evidence.artifact(root, path)),
                Rejected::new(Protected, path)
            );
        }
        ensure!(
            FileType::from_raw_mode(stat.st_mode) != FileType::Directory
                || open_parent(root, path)
                    .and_then(|(parent, _)| Ok(fs::fstat(&parent)?.st_dev == stat.st_dev))?,
            Rejected::new(Protected, path)
        );
        Ok(())
    }

    pub fn protect_scope(
        &self,
        path: &str,
        directory: bool,
        protected_dirs: &[PathBuf],
        evidence: &RecoveryEvidence,
    ) -> Result<()> {
        let normalized = normalized_path(path);
        let pending = if directory {
            evidence.protects_directory(path)
        } else {
            evidence.protects(path)
        };
        ensure!(
            !pending
                && (!self.library_delete || !is_private_staging_path(path))
                && !protected_dirs
                    .iter()
                    .any(|root| root.starts_with(&normalized)),
            Rejected::new(Protected, path)
        );
        Ok(())
    }

    fn check_names(
        &self,
        root: &Path,
        directory: &str,
        workspace: Option<&str>,
        present: &impl Fn(&str) -> bool,
    ) -> Result<()> {
        let pinned =
            open_directory(root, directory).map_err(|error| path_error(error, directory))?;
        let before = stamp(&fs::fstat(&pinned)?);
        let mut expected: BTreeSet<_> = self
            .members
            .keys()
            .filter_map(|path| {
                (parent_path(path) == directory && present(path))
                    .then_some(path.rsplit('/').next().expect("entry name"))
            })
            .collect();
        for entry in Dir::read_from(&pinned)? {
            check_cancelled()?;
            let entry = entry?;
            let name = entry.file_name().to_bytes();
            if matches!(name, b"." | b"..") {
                continue;
            }
            let name =
                std::str::from_utf8(name).map_err(|_| Rejected::new(NewContents, directory))?;
            if workspace.is_some_and(|path| {
                parent_path(path) == directory && path.rsplit('/').next() == Some(name)
            }) {
                continue;
            }
            ensure!(expected.remove(name), Rejected::new(NewContents, directory));
        }
        ensure!(expected.is_empty(), Rejected::new(Missing, directory));
        let current =
            open_directory(root, directory).map_err(|error| path_error(error, directory))?;
        ensure!(
            current.ancestors == pinned.ancestors && stamp(&fs::fstat(&current)?) == before,
            Rejected::new(NewContents, directory)
        );
        Ok(())
    }

    pub fn check_orphan(
        &self,
        root: &Path,
        path: &str,
        staged: Option<&str>,
        evidence: &RecoveryEvidence,
        ignores: &IgnorePath,
    ) -> Result<()> {
        if self.group.is_some()
            || !self.categories.contains(&OrphanLyrics)
            || !self.library_delete && self.categories.contains(&EmptySidecarLyrics)
        {
            return Ok(());
        }
        let (parent, name) = open_parent(root, path).map_err(|error| path_error(error, path))?;
        ensure!(is_lyric(name), Rejected::new(Changed, path));
        let observed = stamp(&fs::fstat(&parent)?);
        if self.library_delete {
            ensure!(
                lyrics::owners(&parent, name)?.is_empty(),
                Rejected::new(Associated, path)
            );
            let current = open_parent(root, path)?.0;
            ensure!(
                current.ancestors == parent.ancestors && stamp(&fs::fstat(&current)?) == observed,
                Rejected::new(Changed, path)
            );
            return Ok(());
        }
        let mut stems = HashSet::new();
        for entry in Dir::read_from(&parent)? {
            check_cancelled()?;
            let entry = entry?;
            let bytes = entry.file_name().to_bytes();
            let Ok(candidate) = std::str::from_utf8(bytes) else {
                return Err(Rejected::new(Protected, path).into());
            };
            if !is_music(Path::new(candidate)) {
                continue;
            }
            let Some(stat) = read_entry(&parent, candidate)? else {
                return Err(Rejected::new(Changed, path).into());
            };
            let rel = Path::new(path).with_file_name(candidate);
            let rel = rel.to_str().expect("UTF-8 mapped operands");
            if staged == Some(rel) {
                continue;
            }
            let owns = match FileType::from_raw_mode(stat.st_mode) {
                FileType::RegularFile => true,
                FileType::Symlink
                    if !ignores(rel) && !evidence.protects(rel) && valid_segment(candidate) =>
                {
                    scan::link_may_own_lyrics(root, rel, evidence.managed(root, rel))
                }
                FileType::Symlink => true,
                _ => false,
            };
            if owns {
                stems.insert(stem_key(stem(candidate)));
            }
        }
        ensure!(
            !lyrics::has_owner(name, &stems),
            Rejected::new(Associated, path)
        );
        let current = open_parent(root, path)?.0;
        ensure!(
            current.ancestors == parent.ancestors && stamp(&fs::fstat(&current)?) == observed,
            Rejected::new(Changed, path)
        );
        Ok(())
    }
}

pub(super) fn valid_path(path: &str) -> bool {
    path.split('/').all(valid_segment)
}

pub(super) fn path_error(error: anyhow::Error, path: &str) -> anyhow::Error {
    match error.downcast_ref::<Errno>() {
        Some(&Errno::NOENT) => Rejected::new(Missing, path).into(),
        Some(&Errno::NOTDIR | &Errno::LOOP) => Rejected::new(Changed, path).into(),
        _ => error.context(format!("inspect cleanup path {path:?}")),
    }
}
