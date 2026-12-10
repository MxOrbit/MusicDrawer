use std::path::{Path, PathBuf};

use anyhow::Result;
use rustix::fs::{AtFlags, Dir, FileType, statat};
use rustix::io::Errno;
use walkdir::WalkDir;

use super::audio::{is_music, open_regular_file};
use super::filesystem::{open_directory, open_parent};
use crate::domain::refinement::RefinementFolder;

const MAX_OPEN_DIRECTORIES: usize = 16;

pub fn resolve_directory(root: &Path, directory: &str) -> Result<PathBuf> {
    open_directory(root, directory)?;
    Ok(if directory.is_empty() {
        root.to_owned()
    } else {
        root.join(directory)
    })
}

fn valid_segment(name: &str) -> bool {
    !matches!(name, "" | "." | "..") && !name.contains(['\\', '\0'])
}

/// Walk on a blocking worker. Sorted sibling entries are buffered by WalkDir.
/// The callback receives each result as soon as it is available.
pub fn walk(
    root: &Path,
    directory: &str,
    visit: impl FnMut(Result<String, String>) -> bool,
) -> Result<()> {
    walk_from(root, directory, None, || true, |_| true, visit)
}

pub(crate) fn valid_file_cursor(directory: &str, after: &str) -> bool {
    after.split('/').all(valid_segment)
        && after != directory
        && Path::new(after).starts_with(directory)
        && is_music(Path::new(after))
}

pub(crate) fn music_page(
    root: &Path,
    directory: &str,
    after: Option<&str>,
    query: &str,
    limit: usize,
    running: impl Fn() -> bool,
) -> Result<Vec<String>> {
    let needle = query.trim().to_lowercase();
    let mut matches = Vec::with_capacity(limit);
    walk_from(
        root,
        directory,
        after.map(Path::new),
        running,
        |path| {
            needle.is_empty()
                || path
                    .to_str()
                    .is_some_and(|path| path.to_lowercase().contains(&needle))
        },
        |entry| {
            if let Ok(path) = entry {
                matches.push(path);
            }
            matches.len() < limit
        },
    )?;
    Ok(matches)
}

fn walk_from(
    root: &Path,
    directory: &str,
    after: Option<&Path>,
    running: impl Fn() -> bool,
    accepts: impl Fn(&Path) -> bool,
    mut visit: impl FnMut(Result<String, String>) -> bool,
) -> Result<()> {
    if !running() {
        return Ok(());
    }
    let selected = resolve_directory(root, directory)?;
    let mut walker = WalkDir::new(&selected)
        .follow_links(false)
        .follow_root_links(false)
        .max_open(MAX_OPEN_DIRECTORIES)
        .sort_by_file_name()
        .into_iter();
    let mut parents = Vec::new();

    while running() {
        let Some(next) = walker.next() else { break };
        let entry = match next {
            Ok(entry) => entry,
            Err(error) => {
                let relative = error
                    .path()
                    .and_then(|path| path.strip_prefix(root).ok())
                    .or_else(|| {
                        error
                            .depth()
                            .checked_sub(1)
                            .and_then(|depth| parents.get(depth).map(PathBuf::as_path))
                    })
                    .unwrap_or(Path::new(directory));
                if !visit(Err(relative.to_string_lossy().into_owned())) {
                    break;
                }
                continue;
            }
        };

        let relative = entry.path().strip_prefix(root)?;
        let file_type = entry.file_type();
        if file_type.is_symlink() {
            continue;
        }
        // A sorted depth-first walk compares path components, including where one name prefixes another.
        let past_cursor =
            after.is_none_or(|after| relative.components().cmp(after.components()).is_gt());

        if file_type.is_dir() {
            if !past_cursor && after.is_some_and(|after| !after.starts_with(relative)) {
                walker.skip_current_dir();
                continue;
            }
            let readable = relative
                .to_str()
                .is_some_and(|path| open_directory(root, path).is_ok());
            if !readable {
                walker.skip_current_dir();
                if !visit(Err(relative.to_string_lossy().into_owned())) {
                    break;
                }
                continue;
            }
            parents.truncate(entry.depth());
            parents.push(relative.to_owned());
        } else if past_cursor && file_type.is_file() && is_music(relative) && accepts(relative) {
            let result = readable_music(root, relative)
                .ok_or_else(|| relative.to_string_lossy().into_owned());
            if !visit(result) {
                break;
            }
        }
    }
    Ok(())
}

fn readable_music(root: &Path, relative: &Path) -> Option<String> {
    let path = relative.to_str()?;
    let (parent, name) = open_parent(root, path).ok()?;
    open_regular_file(&parent, name).ok()?;
    Some(path.to_owned())
}

pub fn directories(root: &Path, directory: &str) -> Result<Vec<String>> {
    Ok(list_children(root, directory, false)?.directories)
}

pub fn music_folder(root: &Path, directory: &str) -> Result<RefinementFolder> {
    list_children(root, directory, true)
}

fn list_children(root: &Path, directory: &str, include_music: bool) -> Result<RefinementFolder> {
    let selected = open_directory(root, directory)?;
    let mut children = RefinementFolder::default();
    for entry in Dir::read_from(&selected)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !valid_segment(name) {
            continue;
        }
        let entries = match statat(&selected, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => match FileType::from_raw_mode(stat.st_mode) {
                FileType::Directory => &mut children.directories,
                FileType::RegularFile if include_music && is_music(Path::new(name)) => {
                    &mut children.files
                }
                _ => continue,
            },
            Err(Errno::NOENT) => continue,
            Err(error) => return Err(error.into()),
        };
        entries.push(if directory.is_empty() {
            name.to_owned()
        } else {
            format!("{directory}/{name}")
        });
    }
    children.directories.sort_unstable();
    children.files.sort_unstable();
    Ok(children)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(target_os = "linux")]
    use std::ffi::OsStr;
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    #[test]
    fn discovers_music_in_order_and_can_stop_early() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        fs::create_dir_all(root.join("records/album"))?;
        fs::create_dir(root.join("records/bonus"))?;
        fs::write(root.join("records/z.WAV"), [])?;
        fs::write(root.join("records/album/song.flac"), [])?;
        fs::write(root.join("records/song.lrc"), [])?;
        fs::write(root.join("outside.mp3"), [])?;
        symlink("album", root.join("records/link"))?;
        symlink("../outside.mp3", root.join("records/link.mp3"))?;
        symlink("records", root.join("alias"))?;

        let mut files = Vec::new();
        walk(root, "records", |item| {
            files.push(item);
            true
        })?;
        assert_eq!(
            files,
            [
                Ok("records/album/song.flac".into()),
                Ok("records/z.WAV".into())
            ]
        );
        assert_eq!(
            directories(root, "records")?,
            ["records/album", "records/bonus"]
        );
        files.clear();
        walk(root, "", |item| {
            files.push(item);
            false
        })?;
        assert_eq!(files, [Ok("outside.mp3".into())]);
        assert!(
            walk(root, "alias", |_| panic!(
                "invalid selection yielded an item"
            ))
            .is_err()
        );
        assert!(walk(&root.join("alias"), "", |_| true).is_err());
        Ok(())
    }

    #[test]
    fn validates_each_directory_component() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        fs::create_dir_all(root.join("real/child"))?;
        symlink("real", root.join("link"))?;
        assert_eq!(resolve_directory(root, "")?, root.as_path());
        assert_eq!(
            resolve_directory(root, "real/child")?,
            root.join("real/child")
        );
        for invalid in [
            "../real",
            "real/../real",
            "/real",
            "real/./child",
            "real//child",
            "real/",
            "link/child",
            "missing",
        ] {
            assert!(resolve_directory(root, invalid).is_err(), "{invalid}");
        }
        Ok(())
    }

    #[test]
    fn reports_a_file_removed_during_the_walk_and_continues() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        for name in ["a.mp3", "b.mp3", "c.mp3"] {
            fs::write(root.join(name), [])?;
        }

        let mut files = Vec::new();
        walk(root, "", |item| {
            if item.as_deref() == Ok("a.mp3") {
                fs::remove_file(root.join("b.mp3")).unwrap();
            }
            files.push(item);
            true
        })?;
        assert_eq!(
            files,
            [Ok("a.mp3".into()), Err("b.mp3".into()), Ok("c.mp3".into())]
        );
        Ok(())
    }

    #[test]
    fn skips_children_when_a_directory_is_replaced_by_a_symlink() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        let outside = tempfile::tempdir()?;
        fs::create_dir(root.join("b"))?;
        fs::write(root.join("a.mp3"), [])?;
        fs::write(outside.path().join("unrelated.mp3"), [])?;

        let mut files = Vec::new();
        walk(root, "", |item| {
            if item.as_deref() == Ok("a.mp3") {
                fs::remove_dir(root.join("b")).unwrap();
                symlink(outside.path(), root.join("b")).unwrap();
            }
            files.push(item);
            true
        })?;
        assert_eq!(files, [Ok("a.mp3".into()), Err("b".into())]);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn reports_a_filename_that_cannot_be_represented_and_keeps_walking() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = &temp.path().canonicalize()?;
        let invalid = OsStr::from_bytes(b"a\xff.mp3");
        fs::write(root.join(invalid), [])?;
        fs::write(root.join("b.mp3"), [])?;
        let mut files = Vec::new();
        walk(root, "", |item| {
            files.push(item);
            true
        })?;
        assert_eq!(files, [Err("a\u{fffd}.mp3".into()), Ok("b.mp3".into())]);
        Ok(())
    }
}
