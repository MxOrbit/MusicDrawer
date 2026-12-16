use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};

use anyhow::Result;
use tokio::task::spawn_blocking;

use super::{Application, Assignment, Input, MusicRun, State, Validation, wait};
use crate::{
    application::{album_planning::normalized, queue},
    domain::jobs::{Job, JobPhase},
    infrastructure::discovery::{ScanPath, ScanRoot},
};

#[derive(Default)]
pub(super) struct Dependencies {
    paths: HashMap<String, String>,
    folders: BTreeMap<String, BTreeSet<String>>,
    edges: HashMap<String, String>,
    cycles: BTreeSet<String>,
}

impl Dependencies {
    pub(super) fn blocks_move(&self, original: &str) -> bool {
        self.edges.values().any(|blocker| blocker == original)
    }

    // A writer can keep us from reading tags at capture time. Its path is
    // nevertheless occupied by another authorized member, not a collision.
    pub fn reserve_unread(&mut self, path: &str) {
        self.paths.insert(normalized(path), path.to_owned());
        self.folders
            .entry(normalized(&crate::domain::organization::album_root_for(
                path,
            )))
            .or_default()
            .insert(path.to_owned());
    }

    pub fn insert(&mut self, original: &str, input: &Input) {
        self.paths
            .insert(normalized(&input.member.path), original.into());
        if input.release.is_some() {
            self.folders
                .entry(normalized(&input.album))
                .or_default()
                .insert(original.into());
        }
    }

    pub fn finish(&mut self, original: &str, input: Option<&Input>) {
        let path = input.map_or(original, |input| &input.member.path);
        let folder = input.map_or_else(
            || crate::domain::organization::album_root_for(path),
            |input| input.album.clone(),
        );
        self.paths.remove(&normalized(path));
        if let Some(members) = self.folders.get_mut(&normalized(&folder)) {
            members.remove(original);
        }
        self.edges.remove(original);
        self.cycles.remove(original);
    }

    fn block(&mut self, original: &str, blocker: String) -> Option<Vec<String>> {
        self.edges.insert(original.into(), blocker);
        let mut cursor = original;
        let mut seen = BTreeSet::new();
        while seen.insert(cursor) {
            cursor = self.edges.get(cursor)?;
        }
        (cursor == original).then(|| seen.into_iter().map(str::to_owned).collect())
    }
}

impl State {
    pub fn unknown_member(&self, input: &Input, independent: bool) -> bool {
        let Some(release) = &input.release else {
            return false;
        };
        if self
            .unsettled
            .values()
            .flatten()
            .any(|candidate| candidate.same_release(release))
        {
            return true;
        }
        // With independent sets a mixed folder can change the assignment of
        // a loose track only if another physical set could also own it.
        independent
            && !input.registered
            && self
                .graph
                .folders
                .get(&normalized(&input.album))
                .is_some_and(|members| members.iter().any(|name| self.unsettled.contains_key(name)))
            && self.inputs.values().any(|other| {
                input.album != other.album
                    && other
                        .release
                        .as_ref()
                        .is_some_and(|candidate| candidate.same_release(release))
            })
    }

    pub fn new_route(&mut self, original: &str) -> bool {
        self.graph.edges.remove(original);
        self.graph.cycles.contains(original)
    }

    // A literal destination file (or the album that currently occupies the
    // requested folder) has priority while its own move is still undecided.
    fn blocker(&self, job: &Job, original: &str, path: &str, album: bool) -> Option<String> {
        let key = normalized(path);
        let may_move = |name: &String| {
            use crate::domain::organization::{ArchiveOutput, MusicBranch};
            let Some(candidate) = self.inputs.get(name) else {
                return true;
            };
            let Some(options) = &job.archive_music else {
                return true;
            };
            match candidate.branch {
                Some(MusicBranch::Album) => options
                    .albums
                    .as_ref()
                    .is_some_and(|rule| rule.output == ArchiveOutput::Move),
                Some(MusicBranch::Track) => options
                    .tracks
                    .as_ref()
                    .is_some_and(|rule| rule.output == ArchiveOutput::Move),
                None => false,
            }
        };
        if album {
            let source = &self.inputs.get(original)?.album;
            let rule = job.archive_music.as_ref()?.albums.as_ref()?;
            return self
                .graph
                .folders
                .get(&key)?
                .iter()
                .find(|&other| {
                    let same_group = matches!(
                        (self.assignments.get(original), self.assignments.get(other)),
                        (Some(Assignment::Album(left)), Some(Assignment::Album(right)))
                            if Arc::ptr_eq(left,right)
                    );
                    other != original
                        && may_move(other)
                        && !same_group
                        && self.inputs.get(other).is_none_or(|candidate| {
                            candidate.album != *source
                                || candidate.release.as_ref().is_some_and(|release| {
                                    rule.directory(release)
                                        .is_ok_and(|proposed| normalized(&proposed) != key)
                                })
                        })
                })
                .cloned();
        }
        self.graph
            .paths
            .get(&key)
            .filter(|&other| other != original && may_move(other))
            .cloned()
    }
}

impl MusicRun {
    pub(super) async fn wait_for(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
        target: &str,
        album: bool,
    ) -> Result<()> {
        wait_for_path(&self.state, app, job, original, target, album).await
    }
}

impl Validation {
    pub(in crate::application::albums) async fn wait_for_file(
        &self,
        app: &Application,
        job: &Job,
        target: &str,
    ) -> Result<()> {
        wait_for_path(&self.state, app, job, &self.original, target, false).await
    }
}

async fn wait_for_path(
    shared: &std::sync::Mutex<State>,
    app: &Application,
    job: &Job,
    original: &str,
    target: &str,
    album: bool,
) -> Result<()> {
    let _checking = app
        .telemetry
        .archive_phase(&job.id, JobPhase::CheckingConflicts);
    let cycle = {
        let mut state = shared.lock().unwrap();
        let Some(blocker) = state.blocker(job, original, target, album) else {
            return Ok(());
        };
        state.graph.block(original, blocker).and_then(|names| {
            names
                .into_iter()
                .map(|name| Some((name.clone(), state.inputs.get(&name)?.clone())))
                .collect::<Option<Vec<_>>>()
        })
    };
    if let Some(cycle) = cycle {
        let _guard = app.mutation.lock().await;
        queue::check_cancelled()?;
        // A delayed lookup or a manual edit can break a previously
        // observed cycle. Require the whole chain to still be real.
        for (_, input) in &cycle {
            app.check_commit_grace(job, &input.member.path, false)
                .await?;
        }
        let valid = changed_input(app, cycle.clone()).await?.is_none();
        let mut state = shared.lock().unwrap();
        let current = valid
            && cycle.iter().all(|(name, input)| {
                state.pending.contains(name)
                    && state
                        .inputs
                        .get(name)
                        .is_some_and(|live| Arc::ptr_eq(input, live))
                    && state
                        .graph
                        .edges
                        .get(name)
                        .is_some_and(|edge| cycle.iter().any(|(other, _)| other == edge))
            });
        for (name, _) in cycle {
            state.graph.edges.remove(&name);
            if current {
                state.graph.cycles.insert(name);
            }
        }
    }
    Err(wait())
}

pub(super) async fn changed_input(
    app: &Application,
    members: Vec<(String, Arc<Input>)>,
) -> Result<Option<String>> {
    if members.is_empty() {
        return Ok(None);
    }
    let root = app.root.clone();
    spawn_blocking(move || {
        let scan = ScanRoot::open(&root)?;
        for (name,input) in members {
            let member = &input.member;
            let current = matches!(scan.exact(&member.path), Ok(ScanPath::Audio(stamp))
                if stamp.physical_identity() == member.observed.identity && stamp.file_identity() == &member.identity && stamp.changed() == member.observed.changed);
            if !current { return Ok(Some(name)); }
        }
        anyhow::Ok(None)
    }).await?
}
