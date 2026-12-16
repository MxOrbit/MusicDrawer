use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use super::{Input, Job, MusicRun, Selections, identity};
use crate::{
    application::albums::music::{Assignment, Edition, State},
    domain::{
        duplicates::matching::ArchiveIdentity,
        organization::{
            ArchiveOutput, MusicArchiveOptions, MusicBranch, UnitStrategy, normalize,
            normalized_artist,
        },
    },
};

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Slot {
    Album(String, u32, u32),
    Track(String, u32, u32),
    Single(String, String),
}

fn slot(
    input: &Input,
    assignment: Option<&Assignment>,
    options: &MusicArchiveOptions,
) -> Option<Slot> {
    let branch = input.branch?;
    if options.unit_selection(branch)?.strategy == UnitStrategy::Independent {
        return None;
    }
    match identity(input) {
        ArchiveIdentity::VerifiedRelease {
            release,
            disc: Some(disc),
            track: Some(track),
        } if disc > 0 && track > 0 => match branch {
            MusicBranch::Album => {
                let Some(Assignment::Album(edition)) = assignment else {
                    return None;
                };
                Some(Slot::Album(edition.members.first()?.0.clone(), disc, track))
            }
            MusicBranch::Track => Some(Slot::Track(release.key(), disc, track)),
        },
        ArchiveIdentity::Single => {
            let media = &input.member.media;
            let title = normalize(media.title.as_deref()?);
            let artist = normalized_artist(media.artist.as_deref()?);
            (!title.is_empty() && !artist.is_empty()).then_some(Slot::Single(title, artist))
        }
        _ => None,
    }
}

fn metadata_enabled(options: &MusicArchiveOptions) -> bool {
    options.albums.as_ref().is_some_and(|rule| {
        rule.unify_album_metadata
            && rule.unit_selection.strategy == UnitStrategy::Merge
            && rule.output != ArchiveOutput::Link
    })
}

// Preserve the observed routes throughout preparation. Publishing another
// group may update the live State and rebuild its edition assignments.
pub(super) struct Routing {
    inputs: BTreeMap<String, Arc<Input>>,
    assignments: HashMap<String, Assignment>,
    compare_albums: bool,
    compare_tracks: bool,
}

impl Routing {
    fn new(state: &State, options: &MusicArchiveOptions) -> Self {
        let compares = |branch| {
            options
                .unit_selection(branch)
                .is_some_and(|rule| rule.strategy != UnitStrategy::Independent)
        };
        Self {
            inputs: state.inputs.clone(),
            assignments: state.assignments.clone(),
            compare_albums: compares(MusicBranch::Album),
            compare_tracks: compares(MusicBranch::Track),
        }
    }

    pub(super) fn matches(&self, path: &str, input: &Input) -> bool {
        let compares = |input: &Input| match input.branch {
            Some(MusicBranch::Album) => self.compare_albums,
            Some(MusicBranch::Track) => self.compare_tracks,
            None => false,
        };
        let saved = self.inputs.get(path);
        if !compares(input) && !saved.is_some_and(|saved| compares(saved)) {
            return true;
        }
        // A newly read or re-routed comparison candidate needs a new plan.
        saved.is_some_and(|saved| {
            saved.branch == input.branch
                && saved.member.path == input.member.path
                && saved.member.identity == input.member.identity
                && saved.member.observed == input.member.observed
        })
    }

    fn edition(&self, path: &str) -> Option<&Arc<Edition>> {
        match self.assignments.get(path) {
            Some(Assignment::Album(edition)) => Some(edition),
            _ => None,
        }
    }

    pub(super) fn group(&self, paths: &[String], options: &MusicArchiveOptions) -> Group {
        let mut group = Group::default();
        for path in paths {
            if let Some(input) = self.inputs.get(path) {
                group.inputs.insert(path.clone(), input.clone());
                if let Some(slot) = slot(input, self.assignments.get(path), options) {
                    group.buckets.entry(slot).or_default().push(path.clone());
                }
            }
            if metadata_enabled(options)
                && let Some(edition) = self.edition(path)
                && let Some((first, _)) = edition.members.first()
            {
                group
                    .editions
                    .entry(first.clone())
                    .or_insert_with(|| edition.clone());
            }
        }
        // An edition may include a read-only member outside the dispatch list.
        // Its observation still participates in the version of the decision.
        for edition in group.editions.values() {
            group.inputs.extend(edition.members.iter().cloned());
        }
        group
    }

    fn components(&self, job: &Job, paths: &[String], selections: &Selections) -> Vec<Vec<String>> {
        let options = job.archive_music.as_ref().expect("archive job");
        let mut paths = paths.iter().map(String::as_str).collect::<Vec<_>>();
        paths.sort_unstable();
        paths.dedup();
        let mut connected = Components((0..paths.len()).collect());
        let mut slots = BTreeMap::<Slot, Vec<usize>>::new();
        let mut editions = HashMap::new();
        let mut donors = HashMap::new();
        let mut anchored = HashMap::new();
        let unify = metadata_enabled(options);
        let contributes = super::super::Application::archives_album_contributions(job);
        for (index, &path) in paths.iter().enumerate() {
            if let Some((key, _)) = selections.anchored.get(path) {
                connect(&mut connected, &mut anchored, key.as_ref(), index);
            }
            if unify
                && let Some((first, _)) = self
                    .edition(path)
                    .and_then(|edition| edition.members.first())
            {
                connect(&mut connected, &mut editions, first.as_str(), index);
            }
            if let Some(input) = self.inputs.get(path)
                && let Some(slot) = slot(input, self.assignments.get(path), options)
            {
                slots.entry(slot).or_default().push(index);
            }
        }
        for (slot, indices) in slots {
            if let [first, rest @ ..] = indices.as_slice() {
                for &index in rest {
                    connected.join(*first, index);
                }
            }
            // Only slots with a possible loser contribute an attachment. A
            // contributor directory must be inspected with every such slot.
            if contributes && matches!(slot, Slot::Album(..)) && indices.len() > 1 {
                for index in indices {
                    let directory = &self.inputs[paths[index]].album;
                    connect(&mut connected, &mut donors, directory.as_str(), index);
                }
            }
        }
        let mut groups = BTreeMap::<usize, Vec<String>>::new();
        for (index, path) in paths.into_iter().enumerate() {
            groups
                .entry(connected.root(index))
                .or_default()
                .push(path.to_owned());
        }
        groups.into_values().collect()
    }
}

#[derive(Default)]
pub(super) struct Group {
    pub(super) inputs: BTreeMap<String, Arc<Input>>,
    pub(super) buckets: BTreeMap<Slot, Vec<String>>,
    pub(super) editions: BTreeMap<String, Arc<Edition>>,
}

impl Group {
    pub(super) fn needs_selection(&self) -> bool {
        !self.editions.is_empty() || self.buckets.values().any(|members| members.len() > 1)
    }
}

impl MusicRun {
    pub(in crate::application::albums::music) fn selection_groups(
        &self,
        job: &Job,
        paths: &[String],
    ) -> Vec<Vec<String>> {
        let options = job.archive_music.as_ref().expect("archive job");
        let routing = Arc::new(Routing::new(&self.state.lock().unwrap(), options));
        let mut selections = self.selections.lock().unwrap();
        let groups = routing.components(job, paths, &selections);
        selections.routing = Some(routing);
        groups
    }
}

struct Components(Vec<usize>);

impl Components {
    fn root(&mut self, mut index: usize) -> usize {
        while self.0[index] != index {
            self.0[index] = self.0[self.0[index]];
            index = self.0[index];
        }
        index
    }

    fn join(&mut self, left: usize, right: usize) {
        let left = self.root(left);
        let right = self.root(right);
        self.0[left.max(right)] = left.min(right);
    }
}

fn connect<'a>(
    components: &mut Components,
    first: &mut HashMap<&'a str, usize>,
    key: &'a str,
    index: usize,
) {
    components.join(*first.entry(key).or_insert(index), index);
}
