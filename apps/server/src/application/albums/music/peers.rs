use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use super::{Evidence, Input};
use crate::domain::organization::{
    ArchiveOutput, MusicArchiveOptions, MusicBranch, ReleaseIdentity, music_releases, normalize,
};

type Inputs = BTreeMap<String, Arc<Input>>;

#[derive(Clone, Copy)]
struct Incoming<'a> {
    release: &'a ReleaseIdentity,
    input: Option<&'a Input>,
}

#[derive(Default)]
struct Editions<'a> {
    by_title: BTreeMap<String, Vec<Incoming<'a>>>,
    by_id: BTreeMap<String, Vec<Incoming<'a>>>,
}

impl<'a> Editions<'a> {
    fn insert(&mut self, incoming: Incoming<'a>) {
        let release = incoming.release;
        if release.usable() {
            let key = release.key();
            if key.starts_with("mb:") {
                self.by_id.entry(key).or_default().push(incoming);
            }
            self.by_title
                .entry(release.normalized_title())
                .or_default()
                .push(incoming);
        }
    }

    fn sponsor(&self, target: &Input, release: &ReleaseIdentity) -> Option<&'a ReleaseIdentity> {
        let title = release.normalized_title();
        let key = release.key();
        let named = self.by_title.get(&title).into_iter().flatten();
        // A verified release ID can survive a translated album title.
        let exact = self
            .by_id
            .get(&key)
            .into_iter()
            .flatten()
            .filter(|incoming| incoming.release.normalized_title() != title);
        let matched: Vec<_> = named
            .chain(exact)
            .filter(|incoming| release.same_release(incoming.release))
            .collect();
        if !ReleaseIdentity::compatible_set(
            matched
                .iter()
                .map(|incoming| incoming.release)
                .chain([release]),
        ) || matched.iter().any(|incoming| {
            incoming
                .input
                .is_some_and(|source| !complementary(source, target))
        }) {
            return None;
        }
        matched
            .iter()
            .find(|incoming| incoming.release.key().starts_with("mb:"))
            .or_else(|| matched.first())
            .map(|incoming| incoming.release)
    }
}

/// An existing album member can join a move when the incoming files add to
/// its edition. Tracks that could occupy the same slot need content proof.
pub(super) fn complementary(source: &Input, target: &Input) -> bool {
    if source.member.path == target.member.path
        || source.member.identity.same_file(&target.member.identity)
    {
        return false;
    }
    let position = |input: &Input| {
        let tags = &input.member.media.cache.as_ref()?.albums;
        let track = music_releases(tags)
            .ok()?
            .into_iter()
            .find(|track| track.slot() == input.member.slot)?;
        Some((track.disc(), track.track()))
    };
    let Some((source_disc, source_track)) = position(source) else {
        return false;
    };
    let Some((target_disc, target_track)) = position(target) else {
        return false;
    };
    if let Some((source, target)) = source_disc.zip(target_disc)
        && source != target
    {
        return true;
    }
    if let Some((source, target)) = source_track.zip(target_track) {
        return source != target;
    }
    let title = |input: &Input| {
        input
            .member
            .media
            .title
            .as_deref()
            .map(normalize)
            .filter(|title| !title.is_empty())
    };
    title(source)
        .zip(title(target))
        .is_some_and(|(source, target)| source != target)
}

pub(super) fn enroll(
    options: &MusicArchiveOptions,
    inputs: &Inputs,
    targets: &Inputs,
    hints: &BTreeMap<String, Vec<ReleaseIdentity>>,
    selected: &mut BTreeSet<String>,
    evidence: &mut BTreeMap<String, Evidence>,
) {
    let Some(destination) = options
        .albums
        .as_ref()
        .filter(|rule| rule.merge_albums && rule.output == ArchiveOutput::Move)
        .and_then(|rule| rule.destination.as_deref())
    else {
        return;
    };
    let mut editions = Editions::default();
    for input in inputs.values() {
        if input.branch == Some(MusicBranch::Album)
            && let Some(release) = &input.release
        {
            editions.insert(Incoming {
                release,
                input: Some(input),
            });
        }
    }
    // Hints keep potential peers pending while a source disc is held. The
    // worker still needs guarded reads and a live source before publishing.
    for (path, releases) in hints {
        if !inputs.contains_key(path)
            && let Some(release) = releases.first()
        {
            editions.insert(Incoming {
                release,
                input: None,
            });
        }
    }
    for (path, target) in targets {
        if selected.contains(path)
            || target.branch != Some(MusicBranch::Album)
            || !Path::new(path).starts_with(destination)
        {
            continue;
        }
        if let Some(release) = target.release.as_ref().filter(|release| release.usable())
            && let Some(source) = editions.sponsor(target, release)
        {
            selected.insert(path.clone());
            evidence.insert(
                path.clone(),
                Evidence {
                    release: release.clone(),
                    source: source.clone(),
                },
            );
        }
    }
}
