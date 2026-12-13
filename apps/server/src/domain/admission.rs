use std::path::{Path, PathBuf};

use serde::Serialize;
use unicode_normalization::UnicodeNormalization;
use utoipa::ToSchema;

use super::{
    jobs::{Job, JobKind, JobStatus},
    organization::album_root_for,
    stats::{ProviderWaiting, WorkWaiting},
};

/// A flat graph keeps shared predecessors and their live waits in one place.
#[derive(Serialize, ToSchema)]
pub(crate) struct QueueNode {
    #[serde(skip)]
    #[schema(ignore)]
    pub position: i64,
    /// Unique queue operation. A deletion opens its original duplicate scan.
    pub id: String,
    pub job_id: String,
    pub kind: JobKind,
    pub status: JobStatus,
    pub deletion: bool,
    pub blockers: Vec<QueueBlocker>,
    pub provider_waiting: Vec<ProviderWaiting>,
    pub file_waiting: i64,
    pub work_waiting: Vec<WorkWaiting>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct QueueBlocker {
    pub id: String,
    /// Operands on this task and its predecessor respectively. Empty means music root.
    pub path: String,
    pub blocking_path: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Access {
    Read,
    Tag,
    Move,
    SingleEdit,
}

#[derive(Debug)]
pub(crate) struct Scope {
    access: Access,
    // Compare normalized components, but show the actual path in the UI.
    paths: Vec<(PathBuf, String)>,
}

pub(crate) fn normalized_path(path: &str) -> PathBuf {
    path.nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .into()
}

impl Scope {
    pub(crate) fn for_job(job: &Job, single_edit: bool, paths: Option<&[String]>) -> Self {
        let access = match job.kind {
            JobKind::Scan | JobKind::FindDuplicates => Access::Read,
            JobKind::Refine if single_edit => Access::SingleEdit,
            JobKind::Tag | JobKind::Refine => Access::Tag,
            JobKind::Rename
            | JobKind::ArchiveTracks
            | JobKind::ArchiveAlbums
            | JobKind::GroupAlbums => Access::Move,
        };
        let mut scope = Self {
            access,
            paths: Vec::new(),
        };
        match paths {
            None => scope.add(&job.directory),
            Some(selected) => {
                for path in selected {
                    if job.kind == JobKind::ArchiveAlbums {
                        scope.add(&album_root_for(path));
                    } else {
                        scope.add_file(path);
                    }
                }
            }
        }
        if let Some(options) = &job.archive {
            scope.add(&options.destination);
        }
        if let Some(options) = &job.archive_albums {
            scope.add(&options.destination);
        }
        if let Some(options) = &job.group_albums {
            scope.add(&options.destination);
            if let Some(extra) = &options.additional_directory {
                scope.add(extra);
            }
        }
        scope.compact();
        scope
    }

    pub(crate) fn deletion(paths: &[String]) -> Self {
        let mut scope = Self {
            access: Access::Move,
            paths: Vec::new(),
        };
        for path in paths {
            scope.add_file(path);
        }
        scope.compact();
        scope
    }

    pub(crate) fn with_extra_paths(mut self, paths: &[String]) -> Self {
        if !paths.is_empty() {
            for path in paths {
                self.add(path);
            }
            self.compact();
        }
        self
    }

    fn add(&mut self, path: &str) {
        self.paths.push((normalized_path(path), path.to_owned()));
    }

    fn add_file(&mut self, path: &str) {
        self.add(path);
        // A same-stem track can share this sidecar. Show the selected song,
        // since the sidecar is only a possible operand until disk inspection.
        let sidecar = Path::new(path).with_extension("lrc");
        self.paths
            .push((normalized_path(&sidecar.to_string_lossy()), path.to_owned()));
    }

    fn compact(&mut self) {
        self.paths.sort_unstable();
        self.paths
            .dedup_by(|next, prev| next.0.starts_with(&prev.0));
    }

    /// Components in a subtree are contiguous in Path's ordering. Advance
    /// the earlier side of the merge instead of comparing every file pair.
    pub(crate) fn conflict(&self, earlier: &Self) -> Option<(String, String)> {
        if self.access == Access::SingleEdit
            || earlier.access == Access::SingleEdit
            || (self.access == Access::Read && earlier.access == Access::Read)
        {
            return None;
        }
        let mut left = self.paths.iter().peekable();
        let mut right = earlier.paths.iter().peekable();
        while let (Some((a, path)), Some((b, previous))) = (left.peek(), right.peek()) {
            if a.starts_with(b) || b.starts_with(a) {
                return Some((path.clone(), previous.clone()));
            }
            if a < b {
                left.next();
            } else {
                right.next();
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::queued;
    use anyhow::Result;

    #[test]
    fn two_large_selections_find_a_shared_lyric_without_expanding_to_the_library() -> Result<()> {
        let job = queued(JobKind::ArchiveTracks, String::new())?;
        let mut left = Vec::new();
        let mut right = Vec::new();
        for index in 0..6686 {
            left.push(format!("album/{index:04}/a.wav"));
            right.push(format!("album/{index:04}/b.wav"));
        }
        let earlier = Scope::for_job(&job, false, Some(&left));
        assert!(Scope::deletion(&right).conflict(&earlier).is_none());
        right.push("Album/6685/Ａ.mp3".into());
        assert_eq!(
            Scope::deletion(&right).conflict(&earlier),
            Some(("Album/6685/Ａ.mp3".into(), "album/6685/a.wav".into()))
        );
        Ok(())
    }

    #[test]
    fn selected_disc_covers_its_siblings_and_retargeted_alias() -> Result<()> {
        let album = queued(JobKind::ArchiveAlbums, String::new())?;
        let scope = Scope::for_job(&album, false, Some(&["Music/Record/Disc 1/a.wav".into()]))
            .with_extra_paths(&["Links/Track.wav".into()]);
        for folder in ["Music/Record/Disc 2", "Links"] {
            let scan = queued(JobKind::Scan, folder.into())?;
            assert!(
                Scope::for_job(&scan, false, None)
                    .conflict(&scope)
                    .is_some()
            );
        }
        let sibling = queued(JobKind::Scan, "Music/Record II".into())?;
        assert!(
            scope
                .conflict(&Scope::for_job(&sibling, false, None))
                .is_none()
        );
        Ok(())
    }
}
