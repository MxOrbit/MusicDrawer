use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use serde::Serialize;
use unicode_normalization::UnicodeNormalization;
use utoipa::ToSchema;

use super::{
    jobs::{Job, JobKind, JobStatus, RunStatus, StageProgress},
    music_unit::{language_base, stem},
    organization::{MusicArchiveOptions, album_root_for},
    sources::FileScope,
    stats::{ProviderWaiting, WorkWaiting},
};

pub(crate) const CLEANUP_WORK_STAGE: &str = "cleanup";
pub(crate) const DUPLICATE_WORK_STAGE: &str = "duplicate_delete";

/// A flat graph keeps shared predecessors and their live waits in one place.
#[derive(Serialize, ToSchema)]
pub(crate) struct QueueNode {
    #[serde(skip)]
    #[schema(ignore)]
    pub position: i64,
    /// Unique queue operation. A deletion opens its original duplicate scan.
    pub id: String,
    pub job_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listener_source_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub listener_directory: Option<String>,
    pub kind: JobKind,
    #[serde(flatten)]
    pub run_status: RunStatus,
    #[serde(skip)]
    #[schema(ignore)]
    pub status: JobStatus,
    pub stages: Vec<StageProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<QueueStep>,
    /// Job whose adapter owns the workflow's current progress and waits.
    #[serde(skip)]
    #[schema(ignore)]
    pub active_step_id: Option<String>,
    #[serde(skip)]
    #[schema(ignore)]
    pub active_step_status: Option<JobStatus>,
    #[serde(skip)]
    #[schema(ignore)]
    pub processed: i64,
    pub deletion: bool,
    /// A queued manual cleanup shown under its original scan.
    pub cleanup_operation: bool,
    pub blockers: Vec<QueueBlocker>,
    /// Unresolved file effects from terminal work. These never gate admission.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub recovery_conflicts: Vec<QueueBlocker>,
    pub provider_waiting: Vec<ProviderWaiting>,
    pub file_waiting: i64,
    pub work_waiting: Vec<WorkWaiting>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct QueueStep {
    pub ordinal: i64,
    pub total: i64,
    pub kind: JobKind,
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

#[derive(Clone, Debug)]
pub(crate) struct Scope {
    access: Access,
    // Compare normalized components, but show the actual path in the UI.
    paths: Vec<(PathBuf, String)>,
    // A direct-child claim intersects files here, but not a subtree rooted
    // at a child directory. Keep that distinction through compaction.
    folders: BTreeMap<PathBuf, String>,
    trees: BTreeSet<PathBuf>,
    // A CUE sheet may be in a disc subdirectory or beside the album.
    // Compare its scope with other shared sheets and with whole directories,
    // but not with unrelated individual audio reads.
    companion_folders: Vec<(PathBuf, String)>,
}

pub(crate) fn normalized_path(path: &str) -> PathBuf {
    path.nfkc()
        .flat_map(char::to_lowercase)
        .collect::<String>()
        .into()
}

impl Scope {
    fn empty(access: Access) -> Self {
        Self {
            access,
            paths: Vec::new(),
            folders: BTreeMap::new(),
            trees: BTreeSet::new(),
            companion_folders: Vec::new(),
        }
    }

    pub(crate) fn for_job(job: &Job, single_edit: bool, paths: Option<&[String]>) -> Self {
        let access = match job.kind {
            JobKind::LibraryDelete => return Self::library_delete(paths.unwrap_or_default()),
            JobKind::CleanupScan
                if job
                    .cleanup_scan
                    .as_ref()
                    .is_some_and(|options| !options.auto_clean.is_empty()) =>
            {
                Access::Move
            }
            JobKind::Scan | JobKind::CleanupScan | JobKind::FindDuplicates | JobKind::Workflow => {
                Access::Read
            }
            JobKind::Refine if single_edit => Access::SingleEdit,
            JobKind::Tag | JobKind::Refine => Access::Tag,
            JobKind::ArchiveMusic => Access::Move,
        };
        let mut scope = Self::empty(access);
        if job.kind == JobKind::Workflow {
            return scope;
        }
        if let Some(selected) = paths {
            let ignored = job.automation_ignore();
            for path in selected {
                if !ignored(path) {
                    scope.add_input(job, path);
                }
            }
        } else if let Some((kind, roots)) = job.event_roots() {
            for path in roots {
                match kind {
                    FileScope::Unit => scope.add_input(job, &path),
                    FileScope::Folder => {
                        scope.folders.insert(normalized_path(&path), path);
                    }
                    FileScope::Tree | FileScope::Source => scope.add_directory(&path),
                }
            }
        } else {
            scope.add_directory(&job.directory);
        }
        if job.event_scope().is_some() && scope.paths.is_empty() && scope.folders.is_empty() {
            return scope;
        }
        if let Some(options) = &job.archive_music {
            for directory in options.target_directories() {
                scope.add_directory(directory);
            }
        }
        scope.compact();
        scope
    }

    pub(crate) fn deletion(paths: &[String]) -> Self {
        let mut scope = Self::empty(Access::Move);
        for path in paths {
            scope.add_file(path);
        }
        scope.compact();
        scope
    }

    pub(crate) fn library_delete(paths: &[String]) -> Self {
        let mut scope = Self::empty(Access::Move);
        scope.paths.extend(
            paths
                .iter()
                .map(|path| (normalized_path(path), path.clone())),
        );
        scope.compact();
        scope
    }

    pub(crate) fn cleanup(directory: &str, extra_paths: &[String]) -> Self {
        let mut scope = Self::deletion(extra_paths);
        scope.add_directory(directory);
        scope.compact();
        scope
    }

    pub(crate) fn cleanup_event(job: &Job, extra_paths: &[String]) -> Self {
        let mut scope = Self::for_job(job, false, None).with_extra_paths(extra_paths);
        scope.access = Access::Move;
        scope
    }

    pub(crate) fn cleanup_targets() -> Self {
        Self::empty(Access::Move)
    }

    pub(crate) fn add_cleanup_path(&mut self, path: &str, directory: bool) {
        if directory {
            self.add_directory(path);
        } else {
            self.paths.push((normalized_path(path), path.to_owned()));
        }
    }

    pub(crate) fn add_cleanup_aliases(&mut self, links: &[(String, String)]) {
        // The operands are compacted before matching link endpoints. A link
        // outside the original scan can still guard a confirmed target.
        let aliases: Vec<_> = links
            .iter()
            .filter_map(
                |(target, link)| match (self.covers(target), self.covers(link)) {
                    (true, false) => Some(link),
                    (false, true) => Some(target),
                    _ => None,
                },
            )
            .collect();
        for path in aliases {
            self.add_cleanup_path(path, false);
        }
        self.compact();
    }

    pub(crate) fn covers(&self, path: &str) -> bool {
        let path = normalized_path(path);
        let end = self.paths.partition_point(|(claim, _)| claim <= &path);
        self.paths[..end]
            .last()
            .is_some_and(|(claim, _)| path.starts_with(claim))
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

    pub(crate) fn with_companion_folders(mut self, directories: &[String]) -> Self {
        if !directories.is_empty() {
            self.companion_folders.extend(
                directories
                    .iter()
                    .map(|path| (normalized_path(path), path.clone())),
            );
            self.compact();
        }
        self
    }

    fn add(&mut self, path: &str) {
        self.paths.push((normalized_path(path), path.to_owned()));
        // `Song.en.wav` owns `Song.en.lrc` while present. Removing it can
        // change what `Song.flac` sees. Reserve the base unit as well.
        if let Some(base) = language_base(stem(path)) {
            let companion = Path::new(path).with_file_name(format!("{base}.lrc"));
            self.paths.push((
                normalized_path(&companion.to_string_lossy()),
                path.to_owned(),
            ));
        }
    }

    fn add_file(&mut self, path: &str) {
        self.add(path);
        // One canonical key covers every extension and language of a stem.
        // Show the selected song until inspection has resolved actual owners.
        let sidecar = Path::new(path).with_extension("lrc");
        self.paths
            .push((normalized_path(&sidecar.to_string_lossy()), path.to_owned()));
    }

    fn add_input(&mut self, job: &Job, path: &str) {
        self.add_file(path);
        // Until metadata is read, an in-place rename may choose any free
        // filename in this directory, including a disambiguated variant.
        if job.event_scope().is_some()
            && let Some(options) = &job.archive_music
            && (options
                .albums
                .as_ref()
                .is_some_and(|rule| rule.destination.is_none() && rule.filename_template.is_some())
                || options.tracks.as_ref().is_some_and(|rule| {
                    rule.destination.is_none() && rule.filename_template.is_some()
                }))
        {
            let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            self.folders
                .insert(normalized_path(parent), parent.to_owned());
        }
        if job.uses_shared_sheets() {
            let folder = album_root_for(path);
            self.companion_folders
                .push((normalized_path(&folder), folder));
        }
    }

    fn add_directory(&mut self, path: &str) {
        let entry = (normalized_path(path), path.to_owned());
        self.trees.insert(entry.0.clone());
        self.paths.push(entry.clone());
        self.companion_folders.push(entry);
    }

    pub(crate) fn compact(&mut self) {
        for paths in [&mut self.paths, &mut self.companion_folders] {
            paths.sort_unstable();
            paths.dedup_by(|next, prev| next.0.starts_with(&prev.0));
        }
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
        self.recovery_conflict(earlier)
    }

    pub(crate) fn recovery_conflict(&self, earlier: &Self) -> Option<(String, String)> {
        overlap(&self.paths, &earlier.paths)
            .or_else(|| self.folder_conflict(earlier))
            .or_else(|| earlier.folder_conflict(self).map(|(a, b)| (b, a)))
            .or_else(|| overlap(&self.companion_folders, &earlier.companion_folders))
    }

    pub(crate) fn file_paths(&self) -> impl Iterator<Item = &str> {
        self.paths.iter().map(|(_, path)| path.as_str())
    }

    fn folder_conflict(&self, other: &Self) -> Option<(String, String)> {
        if self.folders.is_empty() {
            return None;
        }
        for (folder, name) in &self.folders {
            if let Some(previous) = other.folders.get(folder) {
                return Some((name.clone(), previous.clone()));
            }
            let end = other.paths.partition_point(|(path, _)| path <= folder);
            if let Some((path, previous)) = other.paths[..end].last()
                && folder.starts_with(path)
            {
                return Some((name.clone(), previous.clone()));
            }
        }
        for (path, previous) in &other.paths {
            if let Some(name) = path.parent().and_then(|parent| self.folders.get(parent))
                && !other.trees.contains(path)
            {
                return Some((name.clone(), previous.clone()));
            }
        }
        None
    }
}

impl Job {
    pub(crate) fn uses_shared_sheets(&self) -> bool {
        self.event_scope() != Some(FileScope::Unit)
            && self.archive_music.as_ref().is_some_and(|options| {
                options.update_cue || options.target_directories().next().is_some()
            })
    }
}

impl MusicArchiveOptions {
    pub(crate) fn target_directories(&self) -> impl Iterator<Item = &str> {
        [
            self.albums
                .as_ref()
                .and_then(|rule| rule.destination.as_deref()),
            self.albums
                .as_ref()
                .and_then(|rule| rule.additional_directory.as_deref()),
            self.tracks
                .as_ref()
                .and_then(|rule| rule.destination.as_deref()),
        ]
        .into_iter()
        .flatten()
        .chain(self.disposition_directories())
    }
}

fn overlap(
    current: &[(PathBuf, String)],
    previous: &[(PathBuf, String)],
) -> Option<(String, String)> {
    let mut left = current.iter().peekable();
    let mut right = previous.iter().peekable();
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::queued;
    use anyhow::Result;

    #[test]
    fn event_scope_conflicts_respect_depth_empty_units_and_output_roots() -> Result<()> {
        let tag = queued(JobKind::Tag, "".into())?;
        let claim = |scope, paths: &[&str]| {
            Scope::for_job(&tag.clone().with_file_event(scope, paths), false, None)
        };
        let direct = claim(FileScope::Folder, &["", "A", "B"]);
        for (scope, path, conflict) in [
            (FileScope::Folder, "A", true),
            (FileScope::Folder, "A/sub", false),
            (FileScope::Tree, "A/sub", false),
            (FileScope::Tree, "a", true),
            (FileScope::Unit, "B/sub/song.wav", false),
            (FileScope::Unit, "A/song.wav", true),
            (FileScope::Unit, "x.wav", true),
            (FileScope::Unit, "AB/x.wav", false),
            (FileScope::Source, "", true),
        ] {
            let other = claim(scope, &[path]);
            assert_eq!(
                direct.conflict(&other).is_some(),
                conflict,
                "{scope:?} {path}"
            );
            assert_eq!(
                other.conflict(&direct).is_some(),
                conflict,
                "{scope:?} {path}"
            );
        }
        let mut archive = queued(JobKind::ArchiveMusic, "A".into())?;
        archive.archive_music = Some(serde_json::from_str(
            r#"{"tracks":{"destination":"Library"}}"#,
        )?);
        for (paths, expected) in [(vec![], false), (vec!["A/one.wav"], true)] {
            let job = archive.clone().with_file_event(FileScope::Unit, &paths);
            let scope = Scope::for_job(&job, false, None);
            let target = claim(FileScope::Tree, &["Library/Other"]);
            assert_eq!(scope.conflict(&target).is_some(), expected);
            assert!(
                scope
                    .conflict(&claim(FileScope::Unit, &["A/other.wav"]))
                    .is_none()
            );
        }
        Ok(())
    }

    #[test]
    fn music_archive_reserves_both_destinations_extra_links_and_shared_sheets() -> Result<()> {
        let mut music = queued(JobKind::ArchiveMusic, "Inbox".into())?;
        music.archive_music = Some(serde_json::from_value(serde_json::json!({
            "albums":{
                "destination":"Library/Albums",
                "additional_directory":"Links",
                "unit_selection":{"strategy":"best","disposition":"move_to_directory","directory":"Holding"}
            },
            "tracks":{"destination":"Singles"},
            "update_cue":false
        }))?);
        let selected = ["Inbox/Record/CD1/song.wav".into()];
        let archive = Scope::for_job(&music, false, Some(&selected));
        for directory in [
            "library",
            "Singles/Artist",
            "Links",
            "Holding",
            "Inbox/Record/CD2",
        ] {
            let scan = queued(JobKind::Scan, directory.into())?;
            let scope = Scope::for_job(&scan, false, None);
            assert!(scope.conflict(&archive).is_some(), "{directory}");
            assert!(archive.conflict(&scope).is_some(), "{directory}");
        }
        let other = Scope::for_job(
            &queued(JobKind::Scan, "Inbox/Record II".into())?,
            false,
            None,
        );
        assert!(archive.conflict(&other).is_none());
        music.archive_music = Some(serde_json::from_value(serde_json::json!({
            "tracks":{"destination":null,"filename_template":"{title}"},
            "update_cue":false
        }))?);
        assert!(
            Scope::for_job(&music, false, Some(&selected))
                .conflict(&other)
                .is_none()
        );
        music
            .archive_music
            .as_mut()
            .unwrap()
            .tracks
            .as_mut()
            .unwrap()
            .destination = Some(String::new());
        assert!(
            Scope::for_job(&music, false, Some(&selected))
                .conflict(&other)
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn selected_in_place_archive_waits_for_a_target_that_can_contain_its_cue() -> Result<()> {
        let mut archive = queued(JobKind::ArchiveMusic, "Previous".into())?;
        archive.archive_music = Some(serde_json::from_str(
            r#"{"tracks":{"destination":"Record/CD2"}}"#,
        )?);
        let earlier = Scope::for_job(&archive, false, None);
        let mut rename = queued(JobKind::ArchiveMusic, "Record".into())?;
        let options = serde_json::from_str(
            r#"{"tracks":{"destination":null,"filename_template":"{title}"}}"#,
        )?;
        rename.archive_music = Some(options);
        let selection = ["Record/a.wav".to_owned()];
        let later = Scope::for_job(&rename, false, Some(&selection));
        assert_eq!(
            later.conflict(&earlier),
            Some(("Record".into(), "Record/CD2".into()))
        );
        assert_eq!(
            earlier.conflict(&later),
            Some(("Record/CD2".into(), "Record".into()))
        );
        rename.archive_music.as_mut().unwrap().update_cue = false;
        assert!(
            Scope::for_job(&rename, false, Some(&selection))
                .conflict(&earlier)
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn language_suffixed_audio_can_change_a_siblings_lyric_ownership() -> Result<()> {
        let job = queued(JobKind::Tag, String::new())?;
        let base = Scope::for_job(&job, false, Some(&["a/song.wav".into()]));
        let literal = Scope::deletion(&["a/Song.zh-Hant.flac".into()]);
        assert!(base.conflict(&literal).is_some());
        assert!(
            base.conflict(&Scope::deletion(&["a/song.Live.wav".into()]))
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn two_large_selections_find_a_shared_lyric_without_expanding_to_the_library() -> Result<()> {
        let job = queued(JobKind::ArchiveMusic, String::new())?;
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
        let mut album = queued(JobKind::ArchiveMusic, String::new())?;
        album.archive_music = Some(serde_json::from_value(serde_json::json!({
            "albums": {"destination": "Library"}
        }))?);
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
