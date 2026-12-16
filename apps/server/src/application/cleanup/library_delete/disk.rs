use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Result, ensure};
use rustix::fs::{self, AtFlags, Dir, FileType, Stat};
use serde::Serialize;

use super::{DeleteError, DeletionPlan, LibraryDeleteKind as Kind, Track, join, parent};
use crate::{
    application::cleanup::{
        recovery::{is_private_staging_path, observe_link},
        scan::{CleanupDependency, LibraryMount, ScanProof},
    },
    domain::{
        admission::normalized_path,
        cleanup::{CleanupEntry, CleanupEntryKind, CleanupLink, CleanupMember, entry_id},
        music_unit::is_lyric,
    },
    infrastructure::{
        audio::is_music,
        discovery::{ScanPath, ScanRoot, in_scope, valid_segment},
        filesystem::{
            PinnedDirectory, cleanup::stamp, cue, links, lyrics, open_directory, open_parent,
        },
        storage::ManagedLink,
    },
};

#[derive(Clone, Serialize)]
pub(super) struct Snapshot {
    pub(super) kind: Kind,
    bytes: Option<i64>,
    proof: ScanProof,
    link: Option<CleanupLink>,
}

impl Snapshot {
    #[allow(clippy::unnecessary_cast)] // File stat field widths vary by platform.
    fn capture(path: &str, parent: &PinnedDirectory, stat: &Stat) -> Option<Self> {
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => Kind::Directory,
            FileType::Symlink => Kind::Symlink,
            FileType::RegularFile if is_music(Path::new(path)) => Kind::Audio,
            FileType::RegularFile if is_lyric(path) => Kind::Lyrics,
            FileType::RegularFile => Kind::Attachment,
            _ => return None,
        };
        let bytes = (kind != Kind::Directory).then_some(stat.st_size as i64);
        Some(Self {
            kind,
            bytes,
            proof: ScanProof::capture(stat, &parent.ancestors),
            link: None,
        })
    }

    pub(super) fn member(&self, path: &str) -> CleanupMember {
        CleanupMember {
            entry: CleanupEntry {
                id: entry_id(path),
                path: path.to_owned(),
                kind: match self.kind {
                    Kind::Directory => CleanupEntryKind::Directory,
                    Kind::Symlink | Kind::ManagedLink => CleanupEntryKind::Symlink,
                    _ => CleanupEntryKind::File,
                },
                selectable: true,
                bytes: self.bytes,
                modified_at: None,
                preview: None,
                link: self.link.clone(),
                result: None,
            },
            stamp: Some(self.proof.encode()),
        }
    }

    fn regular(&self) -> bool {
        matches!(self.kind, Kind::Audio | Kind::Lyrics | Kind::Attachment)
    }

    fn requires(
        &mut self,
        tracks: &BTreeMap<String, Snapshot>,
        owners: impl IntoIterator<Item = String>,
    ) {
        self.proof.dependencies = owners
            .into_iter()
            .map(|path| CleanupDependency {
                stamp: tracks[&path].proof.version.exact.clone(),
                path,
            })
            .collect();
    }
}

pub(super) struct Captured {
    directory: Option<String>,
    entries: BTreeMap<String, Snapshot>,
    retained: BTreeMap<String, Kind>,
    tree: Option<BTreeMap<String, Snapshot>>,
}

pub(super) fn capture(
    root: &Path,
    tracks: &BTreeMap<String, Track>,
    directory: Option<String>,
    protected: &[String],
) -> Result<Captured> {
    let scan = ScanRoot::open(root)?;
    let mut entries = BTreeMap::new();
    let mut lyric_paths = BTreeSet::new();
    for (path, track) in tracks {
        let (dir, name) = open_parent(root, path).map_err(changed)?;
        let stat = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(changed)?;
        let mut snap = Snapshot::capture(path, &dir, &stat)
            .filter(|snap| snap.kind == Kind::Audio)
            .ok_or(DeleteError::Changed)?;
        ensure!(!is_private_staging_path(path), DeleteError::Unavailable);
        let ScanPath::Audio(audio) = scan.probe(path).map_err(changed)? else {
            return Err(DeleteError::Changed.into());
        };
        ensure!(
            audio.physical_identity() == track.file.identity,
            DeleteError::Changed
        );
        // A new lyric can change the inventory's combined version while the
        // indexed audio and the tags establishing album membership stay intact.
        if track.changed != Some(audio.changed()) {
            ensure!(
                scan.observe(path, &audio).map_err(changed)?.version == track.file.version,
                DeleteError::Changed
            );
        }
        let mut names = lyrics::observed_names(&dir, name).map_err(changed)?;
        names.sort_unstable();
        let (visible, _) = open_parent(root, path).map_err(changed)?;
        ensure!(
            visible.ancestors == dir.ancestors
                && stamp(&fs::statat(&visible, name, AtFlags::SYMLINK_NOFOLLOW).map_err(changed)?)
                    == snap.proof.version.exact,
            DeleteError::Changed
        );
        lyric_paths.extend(names.iter().map(|name| join(parent(path), name)));
        snap.proof.inventory = Some(track.file.clone());
        snap.proof.library_lyrics = Some(names);
        entries.insert(path.clone(), snap);
    }
    let mut retained = BTreeMap::new();
    let mut companions = BTreeMap::new();
    for path in lyric_paths {
        let (dir, name) = open_parent(root, &path).map_err(changed)?;
        let owners = lyrics::owners(&dir, name)
            .map_err(changed)?
            .into_iter()
            .map(|owner| join(parent(&path), &owner))
            .collect::<Vec<_>>();
        if owners.is_empty() || owners.iter().any(|owner| !entries.contains_key(owner)) {
            retained.insert(path, Kind::Lyrics);
            continue;
        }
        let Some(mut snap) = snapshot(root, &path)
            .map_err(changed)?
            .filter(|snap| snap.kind == Kind::Lyrics)
        else {
            retained.insert(path, Kind::Lyrics);
            continue;
        };
        snap.requires(&entries, owners);
        companions.insert(path, snap);
    }

    let mut tree = match directory.as_deref().filter(|dir| !dir.is_empty()) {
        Some(dir)
            if !protected
                .iter()
                .any(|path| normalized_path(path).starts_with(normalized_path(dir))) =>
        {
            album_tree(root, dir, &entries).map_err(changed)?
        }
        _ => None,
    };
    if let Some(directory) = &directory {
        let mut check = |path: String, mut snap: Snapshot| -> Result<()> {
            let references = cue::capture(root, &path).and_then(|file| file.references());
            let inside = !directory.is_empty() && in_scope(directory, &path);
            if !inside
                && !references
                    .as_ref()
                    .is_ok_and(|paths| paths.iter().any(|path| entries.contains_key(path)))
            {
                return Ok(());
            }
            ensure!(
                snapshot(root, &path)?.is_some_and(|current| {
                    current.proof.parents == snap.proof.parents
                        && current.proof.version.exact == snap.proof.version.exact
                }),
                DeleteError::Changed
            );
            match references {
                Ok(paths)
                    if !paths.is_empty() && paths.iter().all(|path| entries.contains_key(path)) =>
                {
                    snap.requires(&entries, paths.into_iter().collect::<BTreeSet<_>>());
                    companions.insert(path, snap);
                }
                _ => {
                    retained.insert(path, Kind::Attachment);
                }
            }
            Ok(())
        };
        if let Some(members) = &tree {
            for (path, entry) in members {
                if entry.kind == Kind::Attachment && is_cue(path) {
                    check(path.clone(), entry.clone()).map_err(changed)?;
                }
            }
        }
        let covered = tree.as_ref().map(|_| directory.as_str());
        visit_external_cues(root, covered, check).map_err(changed)?;
    }
    if tree.as_ref().is_some_and(|entries| {
        entries
            .iter()
            .any(|(path, entry)| entry.kind == Kind::Audio && !tracks.contains_key(path))
    }) {
        tree = None;
    }
    if let Some(members) = &mut tree {
        for (path, member) in members.iter_mut() {
            if member.kind == Kind::Attachment {
                member.requires(&entries, tracks.keys().cloned());
            }
            if member.kind == Kind::Lyrics && !companions.contains_key(path) {
                member.requires(&entries, tracks.keys().cloned());
            }
        }
    }
    entries.extend(companions);
    Ok(Captured {
        directory,
        entries,
        retained,
        tree,
    })
}

impl Captured {
    pub(super) fn regular_paths(&self) -> BTreeSet<&str> {
        self.entries
            .iter()
            .chain(self.tree.iter().flatten())
            .filter_map(|(path, snap)| snap.regular().then_some(path.as_str()))
            .collect()
    }

    pub(super) fn with_links(
        mut self,
        root: &Path,
        links: Vec<ManagedLink>,
        tracks: i64,
    ) -> Result<DeletionPlan> {
        let mut managed = BTreeMap::new();
        for row in links {
            let Some(mut snap) = snapshot(root, &row.link_path).map_err(changed)? else {
                continue;
            };
            let eligible = row.proven_receipt().is_some_and(|receipt| {
                links::owns_alias(root, &receipt).unwrap_or(false)
                    && links::owns_target(root, &receipt).unwrap_or(false)
            });
            if !eligible || is_private_staging_path(&row.link_path) {
                self.retained.insert(row.link_path, snap.kind);
                continue;
            }
            let (parent, _) = open_parent(root, &row.link_path).map_err(changed)?;
            let observed = observe_link(root, &row.link_path, true).map_err(changed)?;
            ensure!(
                observed.matches(&parent, &snap.proof.version.exact),
                DeleteError::Changed
            );
            snap.kind = Kind::ManagedLink;
            snap.proof.link_finding = observed.target.finding();
            snap.link = Some(observed.link);
            let (path, target) = (row.link_path.clone(), row.target_path.clone());
            snap.proof.library_alias = Some(row);
            managed.insert(path, (target, snap));
        }
        if let Some(members) = &self.tree {
            let mut foreign_audio = false;
            for (path, member) in members {
                if member.kind != Kind::Symlink {
                    continue;
                }
                let selected = managed.get(path).is_some_and(|(target, _)| {
                    !self.retained.contains_key(target)
                        && (members.contains_key(target) || self.entries.contains_key(target))
                });
                if !selected {
                    self.retained.insert(path.clone(), Kind::Symlink);
                    foreign_audio |= is_music(Path::new(path));
                }
            }
            if foreign_audio {
                self.tree = None;
            }
        }
        let directory_manifest = self.tree.is_some();
        let mut retained_members = BTreeMap::new();
        if let Some(tree) = self.tree {
            let guarded = self
                .retained
                .keys()
                .filter(|path| tree.contains_key(*path))
                .flat_map(|path| Path::new(path).ancestors().filter_map(Path::to_str))
                .map(str::to_owned)
                .collect::<BTreeSet<_>>();
            for (path, member) in tree {
                if guarded.contains(&path) {
                    self.retained.entry(path.clone()).or_insert(member.kind);
                    retained_members.insert(path, member);
                } else if member.kind != Kind::Symlink {
                    self.entries.entry(path).or_insert(member);
                }
            }
        } else if let Some(directory) = &self.directory {
            self.retained.insert(directory.clone(), Kind::Directory);
        }
        for (path, (target, snap)) in managed {
            if !self.retained.contains_key(&path) && self.entries.contains_key(&target) {
                self.entries.insert(path, snap);
            }
        }
        self.retained
            .retain(|path, _| !self.entries.contains_key(path));
        Ok(DeletionPlan {
            directory: self.directory,
            directory_manifest,
            entries: self.entries,
            retained: self.retained,
            retained_members,
            tracks,
        })
    }
}

fn snapshot(root: &Path, path: &str) -> Result<Option<Snapshot>> {
    let (parent, name) = match open_parent(root, path) {
        Ok(entry) => entry,
        Err(error) if crate::infrastructure::filesystem::denied_path(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    match fs::statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => Ok(Snapshot::capture(path, &parent, &stat)),
        Err(rustix::io::Errno::NOENT) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn album_tree(
    root: &Path,
    directory: &str,
    tracks: &BTreeMap<String, Snapshot>,
) -> Result<Option<BTreeMap<String, Snapshot>>> {
    let Some(entry) =
        snapshot(root, directory)?.filter(|snapshot| snapshot.kind == Kind::Directory)
    else {
        return Ok(None);
    };
    if is_private_staging_path(directory) {
        return Ok(None);
    }
    let mut tree = BTreeMap::from([(directory.to_owned(), entry)]);
    let mut pending = vec![directory.to_owned()];
    while let Some(path) = pending.pop() {
        let dir = open_directory(root, &path)?;
        let before = fs::fstat(&dir)?;
        ensure!(
            stamp(&before) == tree[&path].proof.version.exact,
            DeleteError::Changed
        );
        for child in Dir::read_from(&dir)? {
            let child = child?;
            let name = child.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let Ok(leaf) = name.to_str() else {
                return Ok(None);
            };
            if !crate::infrastructure::discovery::valid_segment(leaf) {
                return Ok(None);
            }
            let full = join(&path, leaf);
            let stat = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
            let Some(entry) = Snapshot::capture(&full, &dir, &stat) else {
                return Ok(None);
            };
            if is_private_staging_path(&full) || before.st_dev != stat.st_dev {
                return Ok(None);
            }
            if entry.kind == Kind::Audio
                && let Some(track) = tracks.get(&full)
            {
                ensure!(
                    track.proof.version.exact == entry.proof.version.exact,
                    DeleteError::Changed
                );
            }
            if entry.kind == Kind::Directory {
                pending.push(full.clone());
            }
            tree.insert(full, entry);
        }
        let visible = open_directory(root, &path)?;
        ensure!(
            visible.ancestors == dir.ancestors && stamp(&fs::fstat(&visible)?) == stamp(&before),
            DeleteError::Changed
        );
    }
    Ok(tracks
        .keys()
        .all(|path| tree.contains_key(path))
        .then_some(tree))
}

fn visit_external_cues(
    root: &Path,
    covered: Option<&str>,
    mut visit: impl FnMut(String, Snapshot) -> Result<()>,
) -> Result<()> {
    let mount = LibraryMount::open(root)?;
    let directory = open_directory(root, "")?;
    let listing = Dir::read_from(&directory)?;
    let mut stack = vec![(String::new(), directory, listing)];
    while let Some((folder, directory, listing)) = stack.last_mut() {
        let Some(entry) = listing.next() else {
            stack.pop();
            continue;
        };
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) if !folder.is_empty() => {
                tracing::debug!(%folder, %error, "could not finish external CUE search in directory");
                stack.pop();
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        let kind = entry.file_type();
        match kind {
            FileType::Directory | FileType::Unknown => {}
            FileType::RegularFile if is_cue(name) => {}
            _ => continue,
        }
        if !valid_segment(name) || is_private_staging_path(name) {
            continue;
        }
        let path = join(folder, name);
        if covered == Some(&path) {
            continue;
        }
        let stat = if kind == FileType::Directory {
            None
        } else {
            match fs::statat(&*directory, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => Some(stat),
                Err(error) => {
                    tracing::debug!(%path, %error, "could not inspect external CUE candidate");
                    continue;
                }
            }
        };
        let kind = stat
            .as_ref()
            .map_or(kind, |stat| FileType::from_raw_mode(stat.st_mode));
        if kind == FileType::Directory {
            let child = directory.open_child(name.as_ref()).and_then(|child| {
                if !mount.contains(&child, "", None)? {
                    return Ok(None);
                }
                let listing = Dir::read_from(&child)?;
                Ok(Some((child, listing)))
            });
            match child {
                Ok(Some((child, listing))) => stack.push((path, child, listing)),
                Ok(None) => {}
                Err(error) => {
                    tracing::debug!(%path, %error, "could not search directory for external CUEs");
                }
            }
        } else if kind == FileType::RegularFile
            && is_cue(name)
            && let Some(stat) = stat
            && mount.contains(directory, name, Some(&stat))?
            && let Some(snap) = Snapshot::capture(&path, directory, &stat)
        {
            visit(path, snap)?;
        }
    }
    Ok(())
}

fn is_cue(path: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("cue"))
}

fn changed(error: impl Into<anyhow::Error>) -> anyhow::Error {
    let error = error.into();
    if error.is::<DeleteError>() {
        error
    } else {
        error.context(DeleteError::Changed)
    }
}
