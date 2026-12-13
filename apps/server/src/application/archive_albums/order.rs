use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    path::Path,
};

use super::super::album_planning::normalized;
use crate::domain::diagnostics::{AlbumAction, AlbumCause, AlbumPlan, SourceLookup};

#[derive(Debug)]
pub(in crate::application) struct Dependency {
    pub blocker: String,
    pub proposed: String,
    pub target: String,
    pub sources: Vec<SourceLookup>,
}

impl fmt::Display for Dependency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Waiting for album directory {:?}", self.blocker)
    }
}

impl std::error::Error for Dependency {}

impl Dependency {
    pub(super) fn cycle_plan(self, source: String) -> AlbumPlan {
        AlbumPlan {
            source,
            proposed: self.proposed,
            target: self.target,
            action: AlbumAction::Cycle,
            cause: AlbumCause::DependencyCycle,
            retained: vec![],
        }
    }
}

/// A folder has at most one next occupied candidate. Only these edges can
/// form a cycle. External waits stay in the durable retry queue instead.
#[derive(Default)]
pub(in crate::application) struct AlbumOrder {
    pending: BTreeMap<String, BTreeSet<String>>,
    ready: VecDeque<String>,
    blocked: BTreeMap<String, Dependency>,
    followers: BTreeMap<String, BTreeSet<String>>,
}

impl AlbumOrder {
    pub(super) fn new(groups: Vec<(String, bool)>) -> Self {
        let mut order = Self::default();
        for (path, deferred) in groups {
            order
                .pending
                .entry(normalized(&path))
                .or_default()
                .insert(path.clone());
            if !deferred {
                order.ready.push_back(path);
            }
        }
        order
    }

    pub(super) fn next(&mut self) -> Option<String> {
        self.ready.pop_front()
    }

    pub(in crate::application) fn dependency(
        &self,
        source: &str,
        proposed: &str,
        candidate: &str,
    ) -> Option<Dependency> {
        let path = normalized(candidate);
        let blocker = Path::new(&path)
            .ancestors()
            .filter_map(|p| p.to_str())
            .take_while(|p| !p.is_empty())
            .filter_map(|p| self.pending.get(p))
            .flatten()
            .find(|album| album.as_str() != source)?;
        Some(Dependency {
            blocker: blocker.to_owned(),
            proposed: proposed.to_owned(),
            target: candidate.to_owned(),
            sources: vec![],
        })
    }

    /// Close only the cycle itself. A follower outside the loop gets another
    /// chance to inspect the real directory after the loop has been retired.
    pub(super) fn wait(&mut self, album: String, edge: Dependency) -> Vec<(String, Dependency)> {
        self.followers
            .entry(edge.blocker.clone())
            .or_default()
            .insert(album.clone());
        self.blocked.insert(album.clone(), edge);
        let mut cursor = album.as_str();
        loop {
            let Some(edge) = self.blocked.get(cursor) else {
                return vec![];
            };
            cursor = &edge.blocker;
            if cursor == album {
                break;
            }
        }
        let mut cycle = vec![];
        let mut cursor = album;
        while let Some(edge) = self.blocked.remove(&cursor) {
            let next = edge.blocker.clone();
            cycle.push((cursor, edge));
            cursor = next;
        }
        cycle
    }

    pub(super) fn finish(&mut self, album: &str) {
        let key = normalized(album);
        if let Some(paths) = self.pending.get_mut(&key) {
            paths.remove(album);
            if paths.is_empty() {
                self.pending.remove(&key);
            }
        }
        if let Some(followers) = self.followers.remove(album) {
            for next in followers {
                if self.blocked.remove(&next).is_some() {
                    self.ready.push_back(next);
                }
            }
        }
    }
}
