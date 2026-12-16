use std::collections::BTreeSet;
use std::path::Path;

use anyhow::Result;
use rustix::fs::{FileType, Stat};

use super::{
    FileEventKind, WatchEvent, is_music, is_staging_path, lyrics, missing, open_parent, stat_entry,
    valid_relative,
};
use crate::domain::music_unit::is_lyric;
use crate::infrastructure::filesystem::{
    attachments, cue,
    release_archive::{artwork_directory, extension, scan_resolution_directory},
};

pub(super) fn inspect(root: &Path, path: &str) -> Result<Option<Stat>> {
    match open_parent(root, path) {
        Ok((parent, name)) => stat_entry(&parent, name),
        Err(error) if missing(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn associated(root: &Path, selected: &Path, event: &WatchEvent) -> Result<Vec<String>> {
    let mut paths = BTreeSet::new();
    for path in std::iter::once(event.path.as_str()).chain(event.from.as_deref()) {
        let audio = is_music(Path::new(path));
        let lyric = is_lyric(path);
        if !audio && !lyric && !attachments::ordinary(path) && extension(path) != "cue" {
            continue;
        }
        let (parent, name) = match open_parent(root, path) {
            Ok(opened) => opened,
            Err(error) if missing(&error) => {
                if audio {
                    paths.insert(path.into());
                }
                continue;
            }
            Err(error) => return Err(error),
        };
        let entry = stat_entry(&parent, name)?;
        if entry.is_some_and(|stat| FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile)
        {
            continue;
        }
        let directory = path.rsplit_once('/').map_or("", |(dir, _)| dir);
        if audio || lyric {
            let owners = if audio {
                paths.insert(path.into());
                if event.kind == FileEventKind::Modified {
                    continue;
                }
                lyrics::displaced_owners(&parent, name)?
            } else {
                lyrics::owners(&parent, name)?
            };
            for owner in owners {
                if valid_relative(&owner)
                    && stat_entry(&parent, &owner)?.is_some_and(|stat| {
                        FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                    })
                {
                    paths.insert(if directory.is_empty() {
                        owner
                    } else {
                        format!("{directory}/{owner}")
                    });
                }
            }
        } else if extension(name) == "cue" {
            // An absent or unreadable sheet cannot establish a FILE relation.
            if let Ok(sheet) = cue::capture(root, path) {
                for reference in sheet.audio_dependencies() {
                    if is_music(Path::new(&reference))
                        && root.join(&reference).starts_with(selected)
                        && !is_staging_path(&reference)
                        && inspect(root, &reference)?.is_some_and(|stat| {
                            FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
                        })
                    {
                        paths.insert(reference);
                    }
                }
            }
        } else {
            // Only the album layout's own audio and recognized disc folders
            // share an attachment. Arbitrary subtrees are separate scopes.
            let album = attachment_directory(root, selected, directory);
            for inventory in attachments::album_inventories(root, album, &[])? {
                paths.extend(inventory.audio().iter().map(|(path, _)| path.clone()));
            }
        }
    }
    Ok(paths.into_iter().collect())
}

fn attachment_directory<'a>(root: &Path, selected: &Path, mut directory: &'a str) -> &'a str {
    while !directory.is_empty() && root.join(directory) != selected {
        let (parent, name) = directory.rsplit_once('/').unwrap_or(("", directory));
        if !artwork_directory(name)
            && !(scan_resolution_directory(name)
                && artwork_directory(parent.rsplit('/').next().unwrap_or("")))
        {
            break;
        }
        directory = parent;
    }
    directory
}
