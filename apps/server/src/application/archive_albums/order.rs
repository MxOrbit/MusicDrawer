use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    fmt,
    future::Future,
    path::Path,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use tokio::sync::{OwnedMutexGuard, OwnedSemaphorePermit};

use super::{
    super::{
        album_planning::normalized,
        queue,
        telemetry::{HttpAdmission, LookupWindow},
    },
    Member, MemberVersion,
    date::LookupMemo,
    scheduler::ColdLookup,
};
use crate::{
    domain::{
        diagnostics::{AlbumAction, AlbumCause, AlbumPlan, SourceLookup},
        organization::ReleaseIdentity,
    },
    infrastructure::{discovery, filesystem::release_archive},
};

#[derive(Debug)]
pub(in crate::application) struct Dependency {
    pub blocker: String,
    pub proposed: String,
    pub target: String,
    pub sources: Vec<SourceLookup>,
    pub(super) revision: Option<String>,
    proof: Option<blake3::Hash>,
    pub(super) adjusted_release: Option<Box<ReleaseIdentity>>,
}

impl fmt::Display for Dependency {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Waiting for album directory {:?}", self.blocker)
    }
}

impl std::error::Error for Dependency {}

impl Dependency {
    pub(super) fn capture(&mut self, members: &[Member], release: ReleaseIdentity) -> Result<()> {
        let mut proof = blake3::Hasher::new();
        for member in members {
            let version = member
                .version
                .as_ref()
                .context("Missing archive member version")?;
            serde_json::to_writer(&mut proof, &(&member.path, &member.identity, version))?;
        }
        self.proof = Some(proof.finalize());
        if self.target != self.proposed {
            self.adjusted_release = Some(Box::new(release));
        }
        Ok(())
    }

    pub(super) async fn current_members(
        &self,
        root: Arc<std::path::PathBuf>,
        album: &str,
    ) -> Result<bool> {
        let album = album.to_owned();
        let observed = tokio::task::spawn_blocking(move || {
            let inventory = release_archive::inventory_observed(&root, &album)?;
            let mut audio = inventory.audio().iter().collect::<Vec<_>>();
            audio.sort_unstable_by_key(|(path, _)| path);
            let mut proof = blake3::Hasher::new();
            for (path, identity) in audio {
                let seen = discovery::observe_file(&root, path, identity)?;
                let version = MemberVersion {
                    physical_identity: seen.identity,
                    version: seen.version,
                    changed: seen.changed,
                };
                serde_json::to_writer(&mut proof, &(path, identity, version))?;
            }
            anyhow::Ok(proof.finalize())
        })
        .await?;
        Ok(observed.ok().is_some_and(|hash| Some(hash) == self.proof))
    }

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

type Pending = Arc<Mutex<BTreeMap<String, BTreeSet<String>>>>;
type Memos = Arc<Mutex<HashMap<String, LookupMemo>>>;
pub(super) type Cycle = Vec<(String, Dependency)>;

pub(in crate::application) struct AlbumOrder {
    pending: Pending,
    commits: Arc<tokio::sync::Mutex<()>>,
    guard: Mutex<Option<OwnedMutexGuard<()>>>,
    pub(super) lookup_memo: Memos,
    window: LookupWindow,
    reservation: Mutex<Option<OwnedSemaphorePermit>>,
}

pub(super) struct Schedule {
    pending: Pending,
    commits: Arc<tokio::sync::Mutex<()>>,
    lookup_memo: Memos,
    pub(super) window: LookupWindow,
    ready: VecDeque<String>,
    woken: VecDeque<String>,
    prefer_retry: bool,
    deferred: BTreeSet<String>,
    cycles: BTreeMap<String, Cycle>,
    blocked: BTreeMap<String, Dependency>,
    followers: BTreeMap<String, BTreeSet<String>>,
}

impl Schedule {
    pub(super) fn new(groups: Vec<(String, bool)>) -> Self {
        let mut pending = BTreeMap::<String, BTreeSet<String>>::new();
        let mut ready = VecDeque::new();
        let mut retries = BTreeSet::new();
        for (path, deferred) in groups {
            pending
                .entry(normalized(&path))
                .or_default()
                .insert(path.clone());
            if deferred {
                retries.insert(path);
            } else {
                ready.push_back(path);
            }
        }
        Self {
            pending: Arc::new(Mutex::new(pending)),
            commits: Arc::default(),
            lookup_memo: Arc::default(),
            window: LookupWindow::new(queue::ACTIVE_FILES),
            ready,
            woken: VecDeque::new(),
            prefer_retry: true,
            deferred: retries,
            cycles: BTreeMap::new(),
            blocked: BTreeMap::new(),
            followers: BTreeMap::new(),
        }
    }

    pub(super) fn worker(&self, reservation: Option<OwnedSemaphorePermit>) -> AlbumOrder {
        AlbumOrder {
            pending: self.pending.clone(),
            commits: self.commits.clone(),
            guard: Mutex::default(),
            lookup_memo: self.lookup_memo.clone(),
            window: self.window.clone(),
            reservation: Mutex::new(reservation),
        }
    }

    pub(super) fn next(&mut self) -> Option<String> {
        if self.prefer_retry
            && let Some(retry) = self.woken.pop_front()
        {
            self.prefer_retry = false;
            return Some(retry);
        }
        self.prefer_retry = true;
        self.ready.pop_front().or_else(|| self.woken.pop_front())
    }

    pub(super) fn defer(&mut self, album: String) {
        self.deferred.insert(album);
    }

    pub(super) fn has_retries(&self) -> bool {
        !self.deferred.is_empty()
    }

    pub(super) fn wake(&mut self, album: String) {
        if self.deferred.remove(&album) {
            self.woken.push_back(album);
        }
    }

    pub(super) fn take_cycle(&mut self, album: &str) -> Option<Cycle> {
        self.cycles.remove(album)
    }

    /// Close only the cycle itself. A follower outside the loop gets another
    /// chance to inspect the real directory after the loop has been retired.
    pub(super) fn wait(&mut self, album: String, edge: Dependency) {
        if !self
            .pending
            .lock()
            .unwrap()
            .get(&normalized(&edge.blocker))
            .is_some_and(|paths| paths.contains(&edge.blocker))
        {
            self.ready.push_back(album);
            return;
        }
        self.followers
            .entry(edge.blocker.clone())
            .or_default()
            .insert(album.clone());
        self.blocked.insert(album.clone(), edge);
        let mut cursor = album.as_str();
        loop {
            let Some(edge) = self.blocked.get(cursor) else {
                return;
            };
            cursor = &edge.blocker;
            if cursor == album {
                break;
            }
        }
        let mut cycle = Vec::new();
        let mut cursor = album.clone();
        while let Some(edge) = self.blocked.remove(&cursor) {
            let next = edge.blocker.clone();
            if let Some(waiters) = self.followers.get_mut(&next) {
                waiters.remove(&cursor);
            }
            cycle.push((cursor, edge));
            cursor = next;
        }
        self.ready.push_front(album.clone());
        self.cycles.insert(album, cycle);
    }

    pub(super) fn finish(&mut self, album: &str) {
        self.lookup_memo.lock().unwrap().remove(album);
        let key = normalized(album);
        let mut pending = self.pending.lock().unwrap();
        if let Some(paths) = pending.get_mut(&key) {
            paths.remove(album);
            if paths.is_empty() {
                pending.remove(&key);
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

impl AlbumOrder {
    pub(super) async fn lookup<F: Future>(&self, query: F) -> Result<F::Output> {
        let reservation = self.reservation.lock().unwrap().take();
        Ok(self
            .window
            .lookup(reservation, query)
            .await
            .map_err(ColdLookup)?)
    }

    pub(super) async fn enter_commit(&self) -> Result<()> {
        let commits = self.commits.clone();
        let guard = match commits.try_lock_owned() {
            Ok(guard) => guard,
            Err(_) => {
                let mut admission = HttpAdmission::start().await;
                queue::interruptible(admission.wait(self.commits.clone().lock_owned())).await?
            }
        };
        self.guard.lock().unwrap().replace(guard);
        Ok(())
    }

    pub(super) fn leave_commit(&self) {
        self.guard.lock().unwrap().take();
    }

    pub(in crate::application) fn dependency(
        &self,
        source: &str,
        proposed: &str,
        candidate: &str,
    ) -> Option<Dependency> {
        let path = normalized(candidate);
        let pending = self.pending.lock().unwrap();
        let blocker = Path::new(&path)
            .ancestors()
            .filter_map(|p| p.to_str())
            .take_while(|p| !p.is_empty())
            .filter_map(|p| pending.get(p))
            .flatten()
            .find(|album| album.as_str() != source)?;
        Some(Dependency {
            blocker: blocker.to_owned(),
            proposed: proposed.to_owned(),
            target: candidate.to_owned(),
            sources: vec![],
            revision: None,
            proof: None,
            adjusted_release: None,
        })
    }
}
