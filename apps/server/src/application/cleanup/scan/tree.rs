use std::path::Path;

use anyhow::{Context, Result, ensure};
use rustix::{
    fd::AsFd,
    fs::{self, AtFlags, Dir, FileType, Stat},
};

use crate::{
    application::diagnostics::error_message,
    domain::cleanup::{
        CleanupCandidate, CleanupCategory, CleanupEntry, CleanupEntryKind, CleanupFinding,
        CleanupFindingKind, CleanupMember, CleanupRecord, CleanupStatus, entry_id,
    },
    infrastructure::{
        audio::is_music,
        discovery::{ReadChanged, in_scope, valid_segment},
        filesystem::{DirectoryId, PinnedDirectory, cleanup::stamp},
    },
};

use super::{basename, proof::ScanProof};

#[derive(Clone)]
pub(super) struct Observation {
    pub(super) path: String,
    pub(super) kind: CleanupEntryKind,
    pub(super) stamp: String,
    pub(super) stat: Stat,
    ancestors: Vec<DirectoryId>,
}

impl Observation {
    fn new(path: String, stat: Stat, ancestors: &[DirectoryId]) -> Self {
        let kind = match FileType::from_raw_mode(stat.st_mode) {
            FileType::Directory => CleanupEntryKind::Directory,
            FileType::RegularFile => CleanupEntryKind::File,
            FileType::Symlink => CleanupEntryKind::Symlink,
            _ => CleanupEntryKind::Other,
        };
        Self {
            path,
            kind,
            stamp: stamp(&stat),
            stat,
            ancestors: ancestors.to_vec(),
        }
    }

    pub(super) fn directory(path: String, directory: &PinnedDirectory) -> Result<Self> {
        let ancestors = &directory.ancestors[..directory.ancestors.len() - 1];
        Ok(Self::new(path, fs::fstat(directory)?, ancestors))
    }

    pub(super) fn name(&self) -> &str {
        basename(&self.path)
    }

    pub(super) fn is_audio_name(&self) -> bool {
        is_music(Path::new(self.name()))
    }

    pub(super) fn is_audio_file(&self) -> bool {
        self.kind == CleanupEntryKind::File && self.is_audio_name()
    }

    pub(super) fn verify_open(&self, fd: impl AsFd) -> Result<()> {
        ensure!(stamp(&fs::fstat(fd)?) == self.stamp, changed(&self.path));
        Ok(())
    }

    pub(super) fn verify_named(&self, parent: impl AsFd) -> Result<()> {
        let found = stat_child(parent, self.name())?;
        ensure!(stamp(&found) == self.stamp, changed(&self.path));
        Ok(())
    }

    pub(super) fn verify_directory(&self, directory: &PinnedDirectory) -> Result<()> {
        ensure!(
            directory.ancestors.split_last().map(|(_, parents)| parents)
                == Some(self.ancestors.as_slice()),
            changed(&self.path)
        );
        self.verify_open(directory)
    }

    pub(super) fn proof(&self) -> ScanProof {
        ScanProof::capture(&self.stat, &self.ancestors)
    }

    #[allow(clippy::unnecessary_cast)] // Stat field widths vary by platform.
    fn as_member(&self) -> CleanupMember {
        let bytes = matches!(
            self.kind,
            CleanupEntryKind::File | CleanupEntryKind::Symlink
        )
        .then(|| self.stat.st_size as i64)
        .filter(|size| *size >= 0);
        let modified_at = (self.stat.st_mtime as i64)
            .checked_mul(1000)
            .and_then(|ms| ms.checked_add(self.stat.st_mtime_nsec as i64 / 1_000_000));
        CleanupMember {
            entry: CleanupEntry {
                id: entry_id(&self.path),
                path: self.path.clone(),
                kind: self.kind,
                bytes,
                modified_at,
                selectable: true,
                preview: None,
                link: None,
                result: None,
            },
            stamp: Some(self.proof().encode()),
        }
    }
}

pub(super) fn changed(path: &str) -> anyhow::Error {
    anyhow::Error::new(ReadChanged).context(format!(
        "Cleanup entry changed during observation at {path:?}"
    ))
}

pub(super) fn diagnostic(
    kind: CleanupFindingKind,
    path: &str,
    detail: impl Into<String>,
) -> CleanupFinding {
    CleanupFinding {
        kind,
        path: path.to_owned(),
        detail: Some(detail.into()),
    }
}

pub(super) fn stat_child(parent: impl AsFd, name: &str) -> Result<Stat> {
    fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .with_context(|| format!("Inspect enumerated entry {name:?}"))
}

#[derive(Default)]
pub(super) struct DirectoryEntries {
    pub(super) names: Vec<Vec<u8>>,
    pub(super) children: Vec<Observation>,
    pub(super) findings: Vec<CleanupFinding>,
}

impl DirectoryEntries {
    pub(super) fn read(
        directory: &PinnedDirectory,
        observed: &Observation,
        check_cancelled: impl Fn() -> Result<()>,
        discovered: impl Fn(),
    ) -> Result<Self> {
        use CleanupFindingKind::IncompleteCoverage;

        let mut listing = Self::default();
        let opened = observed
            .verify_open(directory)
            .and_then(|()| Dir::read_from(directory).context("Open directory enumeration"));
        let entries = match opened {
            Ok(entries) => entries,
            Err(error) => {
                listing.findings.push(diagnostic(
                    IncompleteCoverage,
                    &observed.path,
                    error_message(&error),
                ));
                return Ok(listing);
            }
        };

        for entry in entries {
            check_cancelled()?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    listing.findings.push(diagnostic(
                        IncompleteCoverage,
                        &observed.path,
                        format!("Enumerate directory: {error}"),
                    ));
                    break;
                }
            };
            let name = entry.file_name().to_bytes();
            if dot_entry(name) {
                continue;
            }
            discovered();
            listing.names.push(name.to_owned());
            let Ok(name) = std::str::from_utf8(name) else {
                listing.findings.push(diagnostic(
                    IncompleteCoverage,
                    &observed.path,
                    format!("Directory entry {:?} is not valid UTF-8", entry.file_name()),
                ));
                continue;
            };
            if !valid_segment(name) {
                listing.findings.push(diagnostic(
                    IncompleteCoverage,
                    &observed.path,
                    format!("Directory entry {name:?} is not a supported path component"),
                ));
                continue;
            }
            let path = if observed.path.is_empty() {
                name.to_owned()
            } else {
                format!("{}/{name}", observed.path)
            };
            let visible = stat_child(directory, name).and_then(|stat| {
                // A mountpoint can have a different directory entry inode from
                // the root on the mounted device. On the same device, a
                // mismatch means the enumerated entry cannot be established.
                #[allow(clippy::unnecessary_cast)]
                let matches = stat.st_dev != observed.stat.st_dev
                    || entry.ino() == 0
                    || entry.ino() == stat.st_ino as u64;
                ensure!(matches, changed(&path));
                Ok(stat)
            });
            match visible {
                Ok(stat) => {
                    listing
                        .children
                        .push(Observation::new(path, stat, &directory.ancestors))
                }
                Err(error) => listing.findings.push(diagnostic(
                    IncompleteCoverage,
                    &path,
                    error_message(&error),
                )),
            }
        }
        listing.names.sort_unstable();
        listing
            .children
            .sort_unstable_by(|left, right| left.path.cmp(&right.path));
        Ok(listing)
    }
}

pub(super) fn verify_directory(
    directory: impl AsFd,
    observed: &Observation,
    expected: &[Vec<u8>],
    check_cancelled: impl Fn() -> Result<()>,
) -> Result<()> {
    observed.verify_open(&directory)?;
    let mut names = Vec::new();
    for entry in Dir::read_from(&directory).context("Reopen directory enumeration")? {
        check_cancelled()?;
        let entry = entry.context("Recheck directory entry")?;
        let name = entry.file_name().to_bytes();
        if !dot_entry(name) {
            names.push(name.to_vec());
        }
    }
    names.sort_unstable();
    ensure!(names == expected, changed(&observed.path));
    observed.verify_open(&directory)
}

fn dot_entry(name: &[u8]) -> bool {
    matches!(name, b"." | b"..")
}

pub(super) struct Node {
    pub(super) member: CleanupMember,
    pub(super) categories: Vec<CleanupCategory>,
    pub(super) findings: Vec<CleanupFinding>,
    pub(super) status: CleanupStatus,
    pub(super) suppress_descendants: bool,
    pub(super) recognized: bool,
    pub(super) link_can_own_lyrics: bool,
    pub(super) references: Vec<String>,
    pub(super) children: Vec<Self>,
}

impl Node {
    pub(super) fn new(entry: &Observation) -> Self {
        Self::from_member(entry.as_member())
    }

    pub(super) fn unobserved(path: &str, kind: CleanupEntryKind) -> Self {
        Self::from_member(CleanupMember {
            entry: CleanupEntry {
                id: entry_id(path),
                path: path.to_owned(),
                kind,
                bytes: None,
                modified_at: None,
                selectable: false,
                preview: None,
                link: None,
                result: None,
            },
            stamp: None,
        })
    }

    fn from_member(member: CleanupMember) -> Self {
        Self {
            member,
            categories: Vec::new(),
            findings: Vec::new(),
            status: CleanupStatus::Pending,
            suppress_descendants: false,
            recognized: true,
            link_can_own_lyrics: false,
            references: Vec::new(),
            children: Vec::new(),
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.member.stamp = None;
        self.member.entry.selectable = false;
        self.member.entry.bytes = None;
        self.member.entry.preview = None;
        self.categories.clear();
        self.children.clear();
    }

    pub(super) fn album_findings(&self, album: &str, findings: &mut Vec<CleanupFinding>) {
        for child in &self.children {
            let path = &child.member.entry.path;
            if !child.recognized {
                findings.push(CleanupFinding {
                    kind: CleanupFindingKind::UnknownAlbumContents,
                    path: path.clone(),
                    detail: None,
                });
            }
            if child
                .references
                .iter()
                .any(|target| !in_scope(album, target))
            {
                findings.push(diagnostic(
                    CleanupFindingKind::UnknownAlbumContents,
                    path,
                    "CUE refers outside the album directory",
                ));
            }
            findings.extend(
                child
                    .findings
                    .iter()
                    .filter(|finding| {
                        matches!(
                            finding.kind,
                            CleanupFindingKind::UnknownAlbumContents
                                | CleanupFindingKind::LyricUnreadable
                                | CleanupFindingKind::Busy
                                | CleanupFindingKind::ReadError
                                | CleanupFindingKind::IncompleteCoverage
                                | CleanupFindingKind::LinkUnverifiable
                        )
                    })
                    .cloned(),
            );
            child.album_findings(album, findings);
        }
    }

    pub(super) fn take_members(&mut self) -> Vec<CleanupMember> {
        let mut members = Vec::new();
        let mut children = std::mem::take(&mut self.children);
        children.reverse();
        while let Some(mut child) = children.pop() {
            child.check_selectable();
            members.push(child.member);
            children.extend(child.children.drain(..).rev());
        }
        members
    }

    pub(super) fn record(mut self, members: Vec<CleanupMember>) -> CleanupRecord {
        self.check_selectable();
        if self.member.entry.kind == CleanupEntryKind::Directory
            && self.status != CleanupStatus::ScanIssue
        {
            self.member.entry.bytes = members
                .iter()
                .filter(|member| member.entry.kind != CleanupEntryKind::Directory)
                .try_fold(0_i64, |total, member| {
                    total.checked_add(member.entry.bytes?)
                });
        }
        self.categories.sort_unstable_by_key(|category| {
            CleanupCategory::ALL
                .iter()
                .position(|known| known == category)
        });
        CleanupRecord {
            candidate: CleanupCandidate {
                entry: self.member.entry,
                categories: self.categories,
                status: self.status,
                findings: self.findings,
                member_count: members.len().try_into().unwrap_or(i64::MAX),
            },
            stamp: self.member.stamp,
            members,
        }
    }

    fn check_selectable(&mut self) {
        self.member.entry.selectable &=
            self.status != CleanupStatus::ScanIssue && self.member.stamp.is_some();
    }
}
