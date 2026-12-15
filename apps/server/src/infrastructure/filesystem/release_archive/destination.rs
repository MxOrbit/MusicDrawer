use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use unicode_normalization::UnicodeNormalization;

use super::*;

#[derive(Debug)]
pub(crate) enum Destination {
    /// The first absent component is followed by the remaining proposed suffix.
    Missing(String),
    Directory(DestinationDirectory),
    /// A non-directory component prevents accessing the proposed destination.
    Occupied(String),
    /// Distinct names in one directory normalize to the same path component.
    Ambiguous(Vec<String>),
}

#[derive(Debug)]
pub(crate) struct DestinationDirectory {
    pub path: String,
    pub audio: Vec<(String, FileIdentity)>,
    pub symlinks: Vec<String>,
    pub is_empty: bool,
}

type NameIndex = Arc<[(String, String)]>;

struct IndexedDirectory {
    identity: AlbumIdentity,
    stamp: Stamp,
    names: NameIndex,
}

// Cache namespace entries only. Every lookup reopens/pins the directory and
// checks its change stamp; contents and matched occupants are read afresh.
static DIRECTORY_INDEXES: Mutex<VecDeque<IndexedDirectory>> = Mutex::new(VecDeque::new());
const CACHE_DIRECTORIES: usize = 16;

fn normalized_name(name: &str) -> String {
    if name.is_ascii() {
        name.to_ascii_lowercase()
    } else {
        name.nfkc().flat_map(char::to_lowercase).collect()
    }
}

fn disc_component(template: &str, name: &str, disc: Option<u32>) -> Option<Option<u32>> {
    let name = normalized_name(name);
    let Some((prefix, _)) = template.split_once("{disc}") else {
        return (template == name).then_some(disc);
    };
    if let Some(number) = disc {
        return (template.replace("{disc}", &number.to_string()) == name).then_some(disc);
    }
    let tail = name.strip_prefix(prefix)?;
    let digits = tail.bytes().take_while(u8::is_ascii_digit).count().min(10);
    for length in 1..=digits {
        let value = &tail[..length];
        if let Ok(number) = value.parse::<u32>()
            && number > 0
            && template.replace("{disc}", value) == name
        {
            return Some(Some(number));
        }
    }
    None
}

pub(crate) fn disc_directories(
    root: &Path,
    album: &str,
    templates: &[String],
) -> Result<Vec<String>> {
    let root = MusicRoot::open(root)?;
    let templates = templates
        .iter()
        .map(|template| {
            template
                .split('/')
                .map(|part| {
                    normalized_name(
                        part.trim_matches(|value: char| value == '.' || value.is_whitespace()),
                    )
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let mut found = BTreeSet::new();
    let mut pending = vec![(
        String::new(),
        templates
            .iter()
            .map(|template| (template.as_slice(), None))
            .collect::<Vec<_>>(),
    )];
    while let Some((relative, patterns)) = pending.pop() {
        let path = if relative.is_empty() {
            album.to_owned()
        } else {
            relative_path(album, &relative)
        };
        let directory = root.directory(&path)?;
        let stamp = Stamp::read(&directory)?;
        for name in directory_names(&directory)? {
            let Some(name) = name.to_str().filter(|name| valid_name(name)) else {
                continue;
            };
            let mut matched = relative.is_empty() && disc_directory(name);
            let mut children = Vec::new();
            for (parts, number) in &patterns {
                if let Some((first, rest)) = parts.split_first()
                    && let Some(number) = disc_component(first, name, *number)
                {
                    if rest.is_empty() {
                        matched = true;
                    } else {
                        children.push((rest, number));
                    }
                }
            }
            if !matched && children.is_empty() {
                continue;
            }
            let entry =
                stat(&directory, name)?.ok_or(Rejected(CHANGED, "Disc entry disappeared"))?;
            if FileType::from_raw_mode(entry.st_mode) != FileType::Directory {
                continue;
            }
            let child = relative_path(&relative, name);
            if matched {
                found.insert(child.clone());
            }
            if !children.is_empty() {
                pending.push((child, children));
            }
        }
        let pinned = root.pinned(&path, &directory.ancestors)?;
        ensure!(
            Stamp::read(&pinned)? == stamp,
            Rejected(CHANGED, "Disc directories changed during enumeration")
        );
    }
    Ok(found.into_iter().collect())
}

fn names(
    directory: &PinnedDirectory,
    stamp: Stamp,
    verify_change: impl Fn() -> Result<()>,
) -> Result<NameIndex> {
    let identity = AlbumIdentity::read(directory)?;
    {
        let mut indexes = DIRECTORY_INDEXES.lock().expect("directory index cache");
        if let Some(index) = indexes
            .iter()
            .position(|index| index.identity == identity && index.stamp == stamp)
        {
            let found = indexes.remove(index).expect("cached index");
            let names = found.names.clone();
            indexes.push_front(found);
            return Ok(names);
        }
    }
    let mut entries: Vec<_> = directory_names(directory)?
        .into_iter()
        .filter_map(|name| name.into_string().ok())
        .map(|name| (normalized_name(&name), name))
        .collect();
    verify_change()?;
    entries.sort_unstable();
    let names: NameIndex = entries.into();
    let mut indexes = DIRECTORY_INDEXES.lock().expect("directory index cache");
    indexes.retain(|index| index.identity != identity);
    indexes.push_front(IndexedDirectory {
        identity,
        stamp,
        names: names.clone(),
    });
    indexes.truncate(CACHE_DIRECTORIES);
    Ok(names)
}

pub(super) enum Component {
    Missing,
    Found(String, Stat),
    Occupied(String),
    Ambiguous(Vec<String>),
}

pub(super) fn lookup_component(
    directory: &PinnedDirectory,
    parent: &str,
    proposed: &str,
) -> Result<Component> {
    let lookup = || -> Result<Component> {
        let stamp = Stamp::read(directory)?;
        let verify_change = || {
            ensure!(
                stamp == Stamp::read(directory)?,
                Rejected(
                    CHANGED,
                    "Destination directory changed while inspecting names"
                )
            );
            Ok(())
        };
        let names = names(directory, stamp, verify_change)?;
        let proposed_key = normalized_name(proposed);
        let start = names.partition_point(|(key, _)| key < &proposed_key);
        let end = start + names[start..].partition_point(|(key, _)| key == &proposed_key);
        let result = match &names[start..end] {
            [] => match stat(directory, proposed)? {
                // Filesystems can have additional name equivalences. A
                // native lookup must still see that name as occupied.
                Some(_) => Component::Occupied(relative_path(parent, proposed)),
                None => Component::Missing,
            },
            [(_, name)] if !valid_name(name) || name.len() > MAX_COMPONENT_BYTES => {
                Component::Occupied(relative_path(parent, name))
            }
            [(_, name)] => {
                let entry = stat(directory, name)?.ok_or(Rejected(
                    CHANGED,
                    "Destination entry disappeared while inspecting names",
                ))?;
                Component::Found(name.clone(), entry)
            }
            aliases => Component::Ambiguous(
                aliases
                    .iter()
                    .map(|(_, name)| relative_path(parent, name))
                    .collect(),
            ),
        };
        verify_change()?;
        Ok(result)
    };
    lookup().with_context(|| format!("Probe destination component {proposed:?} in {parent:?}"))
}

pub(super) fn exact_component(
    directory: &PinnedDirectory,
    parent: &str,
    proposed: &str,
) -> Result<Option<Stat>> {
    match lookup_component(directory, parent, proposed)? {
        Component::Missing => Ok(None),
        Component::Found(name, stat) if name == proposed => Ok(Some(stat)),
        Component::Found(name, _) => Err(anyhow!(
            "Destination component {proposed:?} matches on-disk entry {name:?}"
        )
        .context(Rejected(OCCUPIED, "Normalized destination is occupied"))),
        Component::Occupied(path) => Err(anyhow!("Destination spelling is occupied by {path:?}")
            .context(Rejected(OCCUPIED, "Destination is occupied"))),
        Component::Ambiguous(paths) => {
            Err(anyhow!("Destination spellings are ambiguous: {paths:?}")
                .context(Rejected(OCCUPIED, "Normalized destination is occupied")))
        }
    }
}

/// The literal destination must be an accessible directory. Resolve generated
/// path components inside it using their normalized on-disk names.
pub(crate) fn probe_destination(
    root: &Path,
    destination: &str,
    proposed: &str,
) -> Result<Destination> {
    ensure!(
        (destination.is_empty() || valid_path(destination)) && valid_path(proposed),
        Rejected(INVALID, "Destination path is invalid")
    );
    ensure!(
        proposed != destination,
        Rejected(INVALID, "Destination must be below its anchor")
    );
    let mut suffix = suffix(destination, proposed)?;
    let root = MusicRoot::open(root).context("Open music root for destination probe")?;
    ensure!(
        root.fits(proposed, 0),
        Rejected(INVALID, "Destination exceeds the filesystem path limit")
    );
    let mut directory = root
        .directory(destination)
        .and_then(|directory| {
            stat(&directory, ".")?.ok_or(Errno::NOENT)?;
            Ok(directory)
        })
        .with_context(|| format!("Open literal destination anchor {destination:?}"))?;
    let mut path = destination.to_owned();
    while let Some(component) = suffix.next() {
        match lookup_component(&directory, &path, component)? {
            Component::Found(name, entry) => {
                let next = relative_path(&path, &name);
                if FileType::from_raw_mode(entry.st_mode) != FileType::Directory {
                    root.pinned(&path, &directory.ancestors)?;
                    return Ok(Destination::Occupied(next));
                }
                root.volume
                    .descend(&mut directory, &name, &entry)
                    .with_context(|| format!("Open observed destination directory {next:?}"))?;
                path = next;
            }
            Component::Missing => {
                root.pinned(&path, &directory.ancestors)?;
                path = relative_path(&path, component);
                for remaining in suffix {
                    path = relative_path(&path, remaining);
                }
                ensure!(
                    root.fits(&path, 0),
                    Rejected(
                        INVALID,
                        "Observed destination exceeds the filesystem path limit"
                    )
                );
                return Ok(Destination::Missing(path));
            }
            Component::Occupied(pathname) => {
                root.pinned(&path, &directory.ancestors)?;
                return Ok(Destination::Occupied(pathname));
            }
            Component::Ambiguous(paths) => {
                root.pinned(&path, &directory.ancestors)?;
                return Ok(Destination::Ambiguous(paths));
            }
        }
    }
    ensure!(
        root.fits(&path, 0),
        Rejected(
            INVALID,
            "Observed destination exceeds the filesystem path limit"
        )
    );
    read_destination(&root, &directory, path).map(Destination::Directory)
}

fn read_destination(
    root: &MusicRoot<'_>,
    directory: &PinnedDirectory,
    path: String,
) -> Result<DestinationDirectory> {
    let inspect = || {
        let mut result = DestinationDirectory {
            path: path.clone(),
            audio: Vec::new(),
            symlinks: Vec::new(),
            is_empty: false,
        };
        let stamp = Stamp::read(directory)?;
        result.is_empty = read_members(root, directory, &path, true, &mut result)?;
        let current = root.pinned(&path, &directory.ancestors)?;
        ensure!(
            Stamp::read(&current)? == stamp,
            Rejected(CHANGED, "Destination directory changed during inventory")
        );
        result.audio.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        result.symlinks.sort_unstable();
        Ok(result)
    };
    inspect().with_context(|| format!("Inventory destination {path:?}"))
}

fn read_members(
    root: &MusicRoot<'_>,
    directory: &PinnedDirectory,
    parent: &str,
    album_root: bool,
    result: &mut DestinationDirectory,
) -> Result<bool> {
    let stamp = Stamp::read(directory)?;
    let entries = directory_names(directory)?;
    let is_empty = entries.is_empty();
    for name in entries {
        let Some(name) = name.to_str().filter(|name| valid_name(name)) else {
            continue;
        };
        let path = relative_path(parent, name);
        let entry = stat(directory, name)?
            .ok_or(Rejected(
                CHANGED,
                "Destination entry disappeared during inventory",
            ))
            .with_context(|| format!("Inspect destination entry {path:?}"))?;
        match FileType::from_raw_mode(entry.st_mode) {
            FileType::Directory if album_root && disc_directory(name) => {
                let mut child = directory.duplicate()?;
                root.volume
                    .descend(&mut child, name, &entry)
                    .and_then(|()| read_members(root, &child, &path, false, result).map(|_| ()))
                    .with_context(|| format!("Inventory destination disc {path:?}"))?;
            }
            FileType::RegularFile if is_music(Path::new(name)) => {
                root.volume
                    .check_entry(directory, name, &entry)
                    .with_context(|| format!("Check device of destination audio {path:?}"))?;
                result
                    .audio
                    .push((path, FileIdentity::of(&entry).expect("regular audio")));
            }
            FileType::Symlink => result.symlinks.push(path),
            _ => (),
        }
    }
    ensure!(
        stamp == Stamp::read(directory)?,
        Rejected(CHANGED, "Destination directory changed during enumeration")
    );
    Ok(is_empty)
}
