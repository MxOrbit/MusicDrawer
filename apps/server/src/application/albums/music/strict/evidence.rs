use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use rustix::{
    fs::{self, AtFlags, FileType},
    io::Errno,
};
use serde::Serialize;

use super::Input;
use crate::{
    application::queue::check_cancelled,
    domain::music_unit::stem_key,
    infrastructure::{
        audio::{is_music, tagging::archive::LinkMetadata},
        discovery::{ReadChanged, physical_identity},
        filesystem::{
            DirectoryId, FileIdentity, PinnedDirectory,
            activity::{self, EntryStamp, FileGuard, GuardResult, MoveBusy},
            attachments, denied_path, lyrics, open_directory, open_parent,
        },
    },
};

pub(super) type Digest = [u8; 32];

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct UnitKey {
    audio: Digest,
    sidecars: BTreeMap<String, Digest>,
}

#[derive(PartialEq, Eq, Serialize)]
struct Version {
    file: FileIdentity,
    physical: String,
    changed: (i64, i64),
    parents: Vec<DirectoryId>,
}

impl Version {
    #[allow(clippy::unnecessary_cast)] // Stat field widths differ by architecture.
    fn read(root: &Path, path: &str, guard: &FileGuard) -> Result<Self> {
        let (parent, _) = open_parent(root, path).map_err(changed_path)?;
        let file = FileIdentity::from_file(guard.file())?;
        let stat = rustix::fs::fstat(guard.file())?;
        let physical = physical_identity(guard.file(), &file)?;
        ensure!(guard.recheck()?, ReadChanged);
        Ok(Self {
            file,
            physical,
            changed: (stat.st_ctime as i64, stat.st_ctime_nsec as i64),
            parents: parent.ancestors,
        })
    }
}

fn guard(root: &Path, path: &str, expected: Option<&FileIdentity>) -> Result<FileGuard> {
    match activity::try_guard(root, path, expected)? {
        GuardResult::Ready(guard) => Ok(guard),
        GuardResult::Changed => Err(ReadChanged.into()),
        GuardResult::Busy => Err(MoveBusy::at(path)),
    }
}

pub(in crate::application::albums::music) fn digest(guard: &FileGuard) -> Result<Digest> {
    lyrics::guarded_digest(guard)
}

pub(super) struct Unit {
    pub key: UnitKey,
    audio: Version,
    sidecars: Files,
}

impl Unit {
    pub(super) fn read(
        root: &Path,
        input: &Input,
        ignored: &dyn Fn(&str) -> bool,
    ) -> Result<(Digest, Result<Self>)> {
        let member = &input.member;
        let path = &member.path;
        let guard = guard(root, path, Some(&member.identity))?;
        let audio = Version::read(root, path, &guard)?;
        ensure!(
            audio.physical == member.observed.identity && audio.changed == member.observed.changed,
            ReadChanged
        );
        let audio_key = digest(&guard)?;
        let sidecars = read_sidecars(root, path, ignored, true);
        ensure!(Version::read(root, path, &guard)? == audio, ReadChanged);
        let unit = sidecars.map(|(versions, sidecars)| Self {
            key: UnitKey {
                audio: audio_key,
                sidecars,
            },
            audio,
            sidecars: versions,
        });
        Ok((audio_key, unit))
    }

    pub(super) fn verify(
        &self,
        root: &Path,
        path: &str,
        ignored: &dyn Fn(&str) -> bool,
    ) -> Result<()> {
        verify_file(root, path, &self.audio)?;
        verify_sidecars(root, path, &self.sidecars, ignored)
    }

    pub(super) fn stamp(&self, path: &str, album: Option<(&str, &Album)>) -> Result<String> {
        let public = match album {
            Some((name, album)) => album.public_for(name, path),
            None => BTreeMap::new(),
        };
        hash_stamp(
            path,
            &self.audio,
            &self.sidecars,
            album.map(|(name, album)| (name, album.parents.as_slice())),
            &public,
        )
    }
}

type Files = BTreeMap<String, Version>;

fn read_sidecars(
    root: &Path,
    path: &str,
    ignored: &dyn Fn(&str) -> bool,
    hash_all: bool,
) -> Result<(Files, BTreeMap<String, Digest>)> {
    let (parent, directory_stamp, groups) = sidecar_groups(root, path, ignored)?;
    let mut files = BTreeMap::new();
    for name in groups.values().flatten() {
        check_cancelled()?;
        let guard = guard_lyric(root, &parent, &directory_stamp, name)
            .with_context(|| format!("Inspect lyric {name:?}"))?;
        let version = Version::read(root, name, &guard)?;
        files.insert(name.clone(), (version, guard));
    }
    ensure!(
        activity::entry_stamp(root, super::super::directory(path))
            .map_err(changed_path)?
            .as_ref()
            == Some(&directory_stamp),
        ReadChanged
    );
    let mut digests = BTreeMap::new();
    for group in groups.values() {
        for name in group {
            if group.len() > 1 || hash_all {
                let content =
                    digest(&files[name].1).with_context(|| format!("Read lyric {name:?}"))?;
                digests.insert(name.as_str(), content);
            }
        }
    }
    let (_, current_stamp, current) = sidecar_groups(root, path, ignored)?;
    ensure!(
        current == groups
            && (directory_stamp == current_stamp || groups.values().all(|group| group.len() == 1)),
        ReadChanged
    );
    let mut versions = BTreeMap::new();
    for (name, (version, guard)) in files {
        ensure!(Version::read(root, &name, &guard)? == version, ReadChanged);
        versions.insert(name, version);
    }
    lyrics::check_groups(&groups, |a, b| digests[a] == digests[b])?;
    let contents = if hash_all {
        groups
            .iter()
            .map(|(suffix, group)| (suffix.clone(), digests[group[0].as_str()]))
            .collect()
    } else {
        BTreeMap::new()
    };
    Ok((versions, contents))
}

fn guard_lyric(
    root: &Path,
    parent: &PinnedDirectory,
    directory_stamp: &EntryStamp,
    path: &str,
) -> Result<FileGuard> {
    let name = path.rsplit('/').next().expect("lyric name");
    let entry = fs::statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(anyhow::Error::from)
        .map_err(changed_path)?;
    let kind = FileType::from_raw_mode(entry.st_mode);
    if kind != FileType::RegularFile {
        // An unsafe entry observed in a stable directory is a read failure.
        // After a regular file has been sampled, any replacement is transient.
        let (current, _) = open_parent(root, path).map_err(changed_path)?;
        ensure!(
            current.ancestors == parent.ancestors
                && EntryStamp::of(&fs::fstat(&current)?) == *directory_stamp,
            ReadChanged
        );
        let error = match kind {
            FileType::Symlink => Errno::LOOP,
            _ => Errno::INVAL,
        };
        return Err(error).context("Expected a regular lyric file");
    }
    let guard = guard(root, path, None)?;
    ensure!(guard.stamp() == &EntryStamp::of(&entry), ReadChanged);
    Ok(guard)
}

pub(in super::super) fn verify_lyrics(
    root: &Path,
    path: &str,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<()> {
    read_sidecars(root, path, ignored, false)?;
    Ok(())
}

pub(in super::super) struct LinkEvidence {
    pub metadata: LinkMetadata,
    pub sidecars: BTreeMap<String, Digest>,
}

impl LinkEvidence {
    pub(in super::super) fn read(
        root: &Path,
        input: &Input,
        ignored: &dyn Fn(&str) -> bool,
    ) -> Result<Option<(String, Self)>> {
        let member = &input.member;
        let path = &member.path;
        let guard = guard(root, path, Some(&member.identity))?;
        let audio = Version::read(root, path, &guard)?;
        let metadata = match LinkMetadata::read(guard.file(), path) {
            Ok(metadata) => metadata,
            Err(error) => {
                tracing::debug!(%path, %error, "Archive link metadata unavailable for input");
                return Ok(None);
            }
        };
        let (versions, sidecars) = read_sidecars(root, path, ignored, true)?;
        ensure!(Version::read(root, path, &guard)? == audio, ReadChanged);
        let stamp = hash_stamp(path, &audio, &versions, None, &BTreeMap::new())?;
        Ok(Some((stamp, Self { metadata, sidecars })))
    }
}

fn changed_path(error: anyhow::Error) -> anyhow::Error {
    if denied_path(&error) {
        ReadChanged.into()
    } else {
        error
    }
}

fn sidecar_groups(
    root: &Path,
    path: &str,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<(PinnedDirectory, EntryStamp, lyrics::Groups)> {
    let (parent, audio) = open_parent(root, path).map_err(changed_path)?;
    let directory = super::super::directory(path);
    let before = EntryStamp::of(&fs::fstat(&parent)?);
    let paths = lyrics::observed_names(&parent, audio)?
        .into_iter()
        .map(|name| {
            if directory.is_empty() {
                name
            } else {
                format!("{directory}/{name}")
            }
        })
        .filter(|name| !ignored(name));
    let result = lyrics::groups(path, paths)?;
    ensure!(
        open_directory(root, directory)
            .map_err(changed_path)?
            .ancestors
            == parent.ancestors
            && EntryStamp::of(&fs::fstat(&parent)?) == before,
        ReadChanged
    );
    Ok((parent, before, result))
}

fn verify_sidecars(
    root: &Path,
    path: &str,
    expected: &Files,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<()> {
    let (_, _, groups) = sidecar_groups(root, path, ignored)?;
    let paths = groups.values().flatten();
    ensure!(
        paths.clone().count() == expected.len()
            && paths.clone().all(|path| expected.contains_key(path)),
        ReadChanged
    );
    for (name, version) in expected {
        verify_file(root, name, version)?;
    }
    Ok(())
}

fn verify_file(root: &Path, path: &str, version: &Version) -> Result<()> {
    ensure!(
        Version::read(root, path, &guard(root, path, Some(&version.file))?)? == *version,
        ReadChanged
    );
    Ok(())
}

fn check_file(
    root: &Path,
    path: &str,
    expected: Option<&FileIdentity>,
    hash: bool,
) -> Result<(Version, Option<Digest>)> {
    check_cancelled()?;
    let guard = guard(root, path, expected).with_context(|| format!("Inspect {path:?}"))?;
    let version = Version::read(root, path, &guard)?;
    let content = hash.then(|| digest(&guard)).transpose()?;
    Ok((version, content))
}

#[derive(PartialEq, Eq)]
struct AlbumEntries {
    audio: BTreeSet<String>,
    public: BTreeMap<String, FileIdentity>,
    public_in: BTreeMap<String, BTreeSet<String>>,
}

fn public_attachment(path: &str) -> bool {
    attachments::ordinary(path)
        || Path::new(path)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"))
}

fn scan_album(
    root: &Path,
    album: &str,
    discs: &[String],
    ignored: &dyn Fn(&str) -> bool,
) -> Result<AlbumEntries> {
    let inventories = attachments::album_inventories(root, album, discs)?;
    let mut audio = BTreeSet::new();
    let mut public = BTreeMap::new();
    let mut public_in = BTreeMap::<String, BTreeSet<String>>::new();
    for inventory in inventories {
        for (path, _) in inventory.audio() {
            if !ignored(path) {
                audio.insert(path.clone());
            }
        }
        for (path, identity) in inventory.companions() {
            if !ignored(path) && public_attachment(path) {
                public.insert(path.clone(), identity.clone());
                public_in
                    .entry(inventory.album_root().to_owned())
                    .or_default()
                    .insert(path.clone());
            }
        }
        for path in inventory.retained() {
            if ignored(path) {
                continue;
            }
            // A registered custom disc is inspected by its own inventory.
            let within_disc = discs
                .iter()
                .any(|disc| Path::new(album).join(disc).starts_with(path));
            ensure!(
                within_disc || !(public_attachment(path) || is_music(Path::new(path))),
                "Unverified album member or attachment {path:?}"
            );
        }
    }
    Ok(AlbumEntries {
        audio,
        public,
        public_in,
    })
}

fn discs_for<'a>(album: &str, paths: impl IntoIterator<Item = &'a str>) -> Result<Vec<String>> {
    let mut discs = BTreeSet::new();
    for path in paths {
        let parent = Path::new(path)
            .parent()
            .context("Missing music directory")?;
        let disc = parent
            .strip_prefix(album)
            .context("Music is outside album")?;
        if !disc.as_os_str().is_empty() {
            discs.insert(disc.to_str().context("Invalid disc path")?.to_owned());
        }
    }
    Ok(discs.into_iter().collect())
}

pub(super) struct Album {
    pub contents: BTreeMap<String, Digest>,
    versions: Files,
    discs: Vec<String>,
    entries: AlbumEntries,
    parents: Vec<DirectoryId>,
}

impl Album {
    pub(super) fn read<'a>(
        root: &Path,
        album: &str,
        paths: impl IntoIterator<Item = &'a str>,
        ignored: &dyn Fn(&str) -> bool,
    ) -> Result<Self> {
        let paths: BTreeSet<_> = paths.into_iter().collect();
        let discs = discs_for(album, paths.iter().copied())?;
        let parents = open_directory(root, album)?.ancestors;
        let entries = scan_album(root, album, &discs, ignored)?;
        ensure!(
            entries.audio.iter().map(String::as_str).eq(paths),
            "Album membership is incomplete or mixed at {album:?}"
        );
        let mut versions = BTreeMap::new();
        let mut contents = BTreeMap::new();
        for (path, expected) in &entries.public {
            let name = Path::new(path)
                .strip_prefix(album)?
                .to_str()
                .context("Invalid album attachment path")?;
            let (version, content) = check_file(root, path, Some(expected), true)?;
            versions.insert(path.clone(), version);
            ensure!(
                contents
                    .insert(stem_key(name), content.expect("digested attachment"))
                    .is_none(),
                "Multiple public attachments claim the same album-relative path at {album:?}"
            );
        }
        let evidence = Self {
            contents,
            versions,
            discs,
            entries,
            parents,
        };
        evidence.verify(root, album, ignored)?;
        Ok(evidence)
    }

    pub(super) fn verify(
        &self,
        root: &Path,
        album: &str,
        ignored: &dyn Fn(&str) -> bool,
    ) -> Result<()> {
        ensure!(
            open_directory(root, album)?.ancestors == self.parents
                && scan_album(root, album, &self.discs, ignored)? == self.entries,
            ReadChanged
        );
        for (path, version) in &self.versions {
            verify_file(root, path, version)?;
        }
        Ok(())
    }

    fn public_for(&self, album: &str, path: &str) -> BTreeMap<&str, &Version> {
        let (parent, _) = path.rsplit_once('/').unwrap_or(("", path));
        [album, parent]
            .into_iter()
            .filter_map(|directory| self.entries.public_in.get(directory))
            .flatten()
            .map(|path| (path.as_str(), &self.versions[path]))
            .collect()
    }
}

pub(in super::super) fn stamp(root: &Path, path: &str, album: Option<&str>) -> Result<String> {
    stamp_in_scope(root, path, album, &|_| false)
}

pub(in super::super) fn stamp_in_scope(
    root: &Path,
    path: &str,
    album: Option<&str>,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<String> {
    let (audio, _) = check_file(root, path, None, false)?;
    let (sidecars, _) = read_sidecars(root, path, ignored, false)?;
    let (public, ancestry) = if let Some(album) = album {
        let parent = open_directory(root, album)?;
        let discs = discs_for(album, [path])?;
        let entries = scan_album(root, album, &discs, ignored)?;
        let mut public = BTreeMap::new();
        for (name, expected) in &entries.public {
            let (version, _) = check_file(root, name, Some(expected), false)?;
            public.insert(name.clone(), version);
        }
        ensure!(
            open_directory(root, album)?.ancestors == parent.ancestors
                && scan_album(root, album, &discs, ignored)? == entries,
            ReadChanged
        );
        for (name, version) in &public {
            verify_file(root, name, version)?;
        }
        (public, Some(parent.ancestors))
    } else {
        (BTreeMap::new(), None)
    };
    verify_file(root, path, &audio)?;
    verify_sidecars(root, path, &sidecars, ignored)?;
    hash_stamp(
        path,
        &audio,
        &sidecars,
        album.zip(ancestry.as_deref()),
        &public
            .iter()
            .map(|(path, version)| (path.as_str(), version))
            .collect(),
    )
}

fn hash_stamp(
    path: &str,
    audio: &Version,
    sidecars: &Files,
    album: Option<(&str, &[DirectoryId])>,
    public: &BTreeMap<&str, &Version>,
) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    hash.update(b"musicdrawer-archive-mapping-stamp-v1\0");
    serde_json::to_writer(&mut hash, &(path, audio, sidecars, album, public))?;
    Ok(hash.finalize().to_hex().to_string())
}
