use std::{collections::HashSet, path::Path};

use super::{FileScope, Job, JobKind, contains_path};
use crate::domain::music_unit::{is_lyric, language_base, stem, stem_key};

fn valid(path: &str) -> bool {
    path.is_empty()
        || path
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && !part.contains(['\\', '\0']))
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

#[cfg(test)]
impl Job {
    pub(crate) fn with_file_event(mut self, scope: FileScope, paths: &[&str]) -> Self {
        use super::{FileEventKind, FileEventRecord, FileTrigger, JobOrigin, Trigger};
        self.origin = Some(JobOrigin {
            source_id: "library".into(),
            trigger: Trigger::Filesystem,
            file_event: Some(FileEventRecord {
                kind: FileEventKind::Created,
                path: "done".into(),
                from: None,
                first_at: 1,
                last_at: 1,
                count: 1,
                scope,
                filter: FileTrigger {
                    scope,
                    groups: Vec::new(),
                    exclude: Vec::new(),
                    include_unmatched: true,
                },
                quiet: Default::default(),
            }),
            event_paths: paths.iter().map(|p| (*p).to_owned()).collect(),
            ..Default::default()
        });
        self
    }
}

impl Job {
    pub(crate) fn event_scope(&self) -> Option<FileScope> {
        Some(self.origin.as_ref()?.file_event.as_ref()?.scope)
    }

    /// The event narrows input discovery. An authorized output (including a
    /// rename or managed alias) still has to satisfy the frozen folder rules.
    pub(crate) fn output_ignore(&self) -> impl Fn(&str) -> bool + use<> {
        if self.event_scope().is_none() {
            return self.automation_ignore();
        }
        let mut output = self.clone();
        if let Some(origin) = &mut output.origin {
            origin.file_event = None;
            origin.event_paths.clear();
        }
        output.automation_ignore()
    }

    pub(crate) fn output_ignored(&self, path: &str) -> bool {
        self.output_ignore()(path)
    }

    pub(crate) fn archive_directory_in_scope(&self, directory: &str) -> bool {
        match self.event_roots() {
            None => !self.automation_ignores(directory),
            Some((FileScope::Unit, _)) => false,
            Some((FileScope::Folder, roots)) => roots.iter().any(|root| root == directory),
            Some((_, roots)) => {
                !self.output_ignored(directory)
                    && roots.iter().any(|root| contains_path(root, directory))
            }
        }
    }

    pub(crate) fn automation_walk_ignore(&self) -> impl Fn(&str, bool) -> bool + use<> {
        let directory = self.automation_directory_ignore();
        let file = self.automation_ignore();
        move |path, is_directory| {
            if is_directory {
                directory(path)
            } else {
                file(path)
            }
        }
    }

    /// All paths are library-relative. An empty selection stays empty, even
    /// when the trigger came from a marker or a now missing audio file.
    pub(crate) fn event_roots(&self) -> Option<(FileScope, Vec<String>)> {
        let scope = self.event_scope()?;
        let origin = self.origin.as_ref()?;
        let ignored = self.output_ignore();
        let roots = match scope {
            FileScope::Source => std::slice::from_ref(&self.directory),
            _ => origin
                .verified_event_paths
                .as_deref()
                .unwrap_or(&origin.event_paths),
        };
        let mut roots: Vec<_> = roots
            .iter()
            .filter(|path| {
                valid(path)
                    && contains_path(&self.directory, path)
                    && (scope != FileScope::Unit || **path != self.directory)
                    && !ignored(path)
            })
            .cloned()
            .collect();
        roots.sort_unstable_by(|a, b| Path::new(a).cmp(Path::new(b)));
        roots.dedup_by(|next, prev| {
            *next == *prev || (scope == FileScope::Tree && contains_path(prev, next))
        });
        Some((scope, roots))
    }

    /// A traversal can pass through a parent without acquiring it as input.
    /// In particular a folder event never descends into an unselected child.
    pub(crate) fn automation_directory_ignore(&self) -> impl Fn(&str) -> bool + use<> {
        let ignored = self.output_ignore();
        let mut directories = HashSet::new();
        let mut trees = HashSet::new();
        let event = self.event_roots();
        if let Some((scope, roots)) = &event {
            for root in roots {
                let directory = if *scope == FileScope::Unit {
                    parent(root)
                } else {
                    root
                };
                directories.extend(Path::new(directory).ancestors().map(Path::to_owned));
                if matches!(scope, FileScope::Tree | FileScope::Source) {
                    trees.insert(Path::new(root).to_owned());
                }
            }
        }
        move |path| {
            ignored(path)
                || (event.is_some()
                    && !directories.contains(Path::new(path))
                    && !Path::new(path).ancestors().any(|p| trees.contains(p)))
        }
    }

    pub(crate) fn event_exclusion(&self) -> impl Fn(&str) -> bool + use<> {
        let scope = self.event_scope();
        let mut paths = HashSet::new();
        let mut lyrics = HashSet::new();
        if let Some((scope, roots)) = self.event_roots() {
            for path in roots {
                if scope == FileScope::Unit && self.kind == JobKind::CleanupScan {
                    lyrics.insert((parent(&path).to_owned(), stem_key(stem(&path))));
                }
                paths.insert(path);
            }
        }
        move |path| {
            let Some(scope) = scope else {
                return false;
            };
            if !valid(path) || path.is_empty() {
                return true;
            }
            match scope {
                FileScope::Unit => {
                    if paths.contains(path) {
                        return false;
                    }
                    if lyrics.is_empty() || !is_lyric(path) {
                        return true;
                    }
                    let name = stem(path);
                    !std::iter::once(name)
                        .chain(language_base(name))
                        .any(|base| lyrics.contains(&(parent(path).to_owned(), stem_key(base))))
                }
                FileScope::Folder => !paths.contains(parent(path)),
                FileScope::Tree | FileScope::Source => !Path::new(path)
                    .ancestors()
                    .skip(1)
                    .any(|ancestor| paths.contains(ancestor.to_str().unwrap_or_default())),
            }
        }
    }
}
