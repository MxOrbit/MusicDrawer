use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use serde::Serialize;

use super::Input;
use crate::{
    application::queue::check_cancelled,
    domain::music_unit::{lyric_suffix, stem_key},
    infrastructure::{
        audio::{is_music, tagging::archive::LinkMetadata},
        discovery::{ReadChanged, physical_identity},
        filesystem::{
            DirectoryId, FileIdentity,
            activity::{self, FileGuard, GuardResult, MoveBusy},
            attachments, lyrics, open_directory, open_parent,
        },
    },
};

type Digest = [u8; 32];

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
        let (parent, _) = open_parent(root, path)?;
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
    let size = guard.file().metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    let mut reader = guard.file().take(size.saturating_add(1));
    let mut buffer = vec![0; 64 * 1024];
    loop {
        check_cancelled()?;
        let length = match reader.read(&mut buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if length == 0 {
            break;
        }
        hasher.update(&buffer[..length]);
    }
    ensure!(hasher.count() == size && guard.recheck()?, ReadChanged);
    Ok(*hasher.finalize().as_bytes())
}

pub(super) struct Unit {
    pub key: UnitKey,
    audio: Version,
    sidecars: Files,
}

impl Unit {
    pub(super) fn read(root: &Path, input: &Input, ignored: &dyn Fn(&str) -> bool) -> Result<Self> {
        let member = &input.member;
        let path = &member.path;
        let guard = guard(root, path, Some(&member.identity))?;
        let audio = Version::read(root, path, &guard)?;
        ensure!(
            audio.physical == member.observed.identity && audio.changed == member.observed.changed,
            ReadChanged
        );
        let paths = sidecar_paths(root, path, ignored)?;
        let audio_key = digest(&guard)?;
        let (versions, sidecars) = read_sidecars(root, paths, &|_| true)?;
        let unit = Self {
            key: UnitKey {
                audio: audio_key,
                sidecars,
            },
            audio,
            sidecars: versions,
        };
        ensure!(guard.recheck()?, ReadChanged);
        unit.verify(root, path, ignored)?;
        Ok(unit)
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
    paths: BTreeMap<String, String>,
    hash: &dyn Fn(&str) -> bool,
) -> Result<(Files, BTreeMap<String, Digest>)> {
    let mut versions = BTreeMap::new();
    let mut contents = BTreeMap::new();
    for (suffix, name) in paths {
        let (version, content) = check_file(root, &name, None, hash(&name))?;
        versions.insert(name, version);
        if let Some(content) = content {
            contents.insert(suffix, content);
        }
    }
    Ok((versions, contents))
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
        let paths = sidecar_paths(root, path, &|_| false)?;
        let (versions, sidecars) = read_sidecars(root, paths, &|name| !ignored(name))?;
        ensure!(Version::read(root, path, &guard)? == audio, ReadChanged);
        verify_sidecars(root, path, &versions, &|_| false)?;
        let stamp = hash_stamp(path, &audio, &versions, None, &BTreeMap::new())?;
        Ok(Some((stamp, Self { metadata, sidecars })))
    }
}

fn sidecar_paths(
    root: &Path,
    path: &str,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<BTreeMap<String, String>> {
    let (parent, audio) = open_parent(root, path)?;
    let directory = super::super::directory(path);
    let before = activity::entry_stamp(root, directory)?;
    let mut result = BTreeMap::new();
    for name in lyrics::observed_names(&parent, audio)? {
        // The shared lyric index accounts for literal language-suffixed
        // tracks and permits multiple versions of a stem to share the file.
        let suffix = stem_key(lyric_suffix(audio, &name).context("Unrecognized sidecar suffix")?);
        let relative = if directory.is_empty() {
            name
        } else {
            format!("{directory}/{name}")
        };
        if ignored(&relative) {
            continue;
        }
        ensure!(
            result.insert(suffix, relative).is_none(),
            "Multiple sidecars claim the same language and format at {path:?}"
        );
    }
    ensure!(
        open_directory(root, directory)?.ancestors == parent.ancestors
            && activity::entry_stamp(root, directory)? == before,
        ReadChanged
    );
    Ok(result)
}

fn verify_sidecars(
    root: &Path,
    path: &str,
    expected: &Files,
    ignored: &dyn Fn(&str) -> bool,
) -> Result<()> {
    let paths = sidecar_paths(root, path, ignored)?;
    ensure!(
        paths.len() == expected.len() && paths.values().all(|path| expected.contains_key(path)),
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
    let paths = sidecar_paths(root, path, ignored)?;
    let (sidecars, _) = read_sidecars(root, paths, &|_| false)?;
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
