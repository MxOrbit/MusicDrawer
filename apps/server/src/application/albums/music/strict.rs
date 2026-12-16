mod evidence;

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};

use anyhow::Result;

use super::{Input, failures::Issue};
use crate::{
    application::queue::check_cancelled,
    domain::organization::{ArchiveReleaseTrack, MusicBranch, ReleaseIdentity, music_releases},
};
use evidence::{Album, Digest, Unit, UnitKey};

pub(super) use evidence::{LinkEvidence, digest, stamp, stamp_in_scope, verify_lyrics};

const AMBIGUOUS: &str = "archive_mapping_ambiguous";
const UNVERIFIED: &str = "archive_mapping_unverified";
const DIFFERENT: &str = "archive_mapping_different";

type Inputs = BTreeMap<String, Arc<Input>>;
type Pairs<'a> = Vec<(&'a str, &'a str)>;

pub(super) enum Unobserved {
    Unknown(Option<Digest>),
    Track(Digest),
    Album(Vec<ReleaseIdentity>),
}

#[derive(Default, Debug)]
pub(super) struct Comparison {
    pub pairs: BTreeMap<String, String>,
    pub issues: BTreeMap<String, &'static str>,
    pub failures: BTreeMap<String, Issue>,
    pub peers: BTreeMap<String, String>,
    /// Stamps captured by the reads that established each pair.
    pub stamps: BTreeMap<String, String>,
}

#[cfg(test)]
fn compare(
    root: &Path,
    sources: &Inputs,
    targets: &Inputs,
    merge_albums: bool,
) -> Result<Comparison> {
    compare_in_scope(root, sources, targets, merge_albums, &|_| false, &[])
}

pub(super) fn compare_in_scope(
    root: &Path,
    sources: &Inputs,
    targets: &Inputs,
    merge_albums: bool,
    ignored: &dyn Fn(&str) -> bool,
    unobserved: &[Unobserved],
) -> Result<Comparison> {
    if targets.is_empty() {
        return Ok(Comparison::default());
    }
    let mut result = Comparison::default();
    let sources = Observed::read(root, sources, ignored, &mut result.failures)?;
    let targets = Observed::read(root, targets, ignored, &mut result.failures)?;
    for (&path, target) in &targets.tracks {
        let reason = if target.unit.is_some()
            && (target.input.branch != Some(MusicBranch::Album) || target.release().is_some())
        {
            DIFFERENT
        } else {
            UNVERIFIED
        };
        result.issues.insert(path.to_owned(), reason);
    }
    compare_tracks(root, &sources, &targets, unobserved, &mut result)?;
    compare_albums(
        root,
        &sources,
        &targets,
        merge_albums,
        unobserved,
        &mut result,
    )?;
    Ok(result)
}

struct Track<'a> {
    input: &'a Input,
    audio: Option<Digest>,
    unit: Option<Unit>,
}

impl Track<'_> {
    fn stamp(&self, album: Option<(&str, &Album)>) -> Result<String> {
        self.unit
            .as_ref()
            .expect("matched unit")
            .stamp(&self.input.member.path, album)
    }

    fn release(&self) -> Option<&ReleaseIdentity> {
        self.input
            .release
            .as_ref()
            .filter(|release| release.usable())
    }

    fn release_track(&self) -> Option<ArchiveReleaseTrack> {
        let member = &self.input.member;
        let tags = &member.media.cache.as_ref()?.albums;
        music_releases(tags)
            .ok()?
            .into_iter()
            .find(|track| track.slot() == member.slot)
    }

    fn position(&self) -> Option<(u32, u32)> {
        let release = self.release_track()?;
        Some((release.disc().unwrap_or(1), release.track()?))
    }

    fn same_file(&self, other: &Self) -> bool {
        self.input.member.path == other.input.member.path
            || self
                .input
                .member
                .identity
                .same_file(&other.input.member.identity)
    }
}

struct Observed<'a> {
    tracks: BTreeMap<&'a str, Track<'a>>,
    albums: BTreeMap<&'a str, AlbumTracks<'a>>,
    ignored: &'a dyn Fn(&str) -> bool,
}

struct AlbumTracks<'a> {
    members: Vec<&'a str>,
    evidence: Option<Album>,
}

impl<'a> Observed<'a> {
    fn read(
        root: &Path,
        inputs: &'a Inputs,
        ignored: &'a dyn Fn(&str) -> bool,
        failures: &mut BTreeMap<String, Issue>,
    ) -> Result<Self> {
        let mut tracks = BTreeMap::new();
        let mut containers = BTreeMap::<&str, Vec<&str>>::new();
        for (path, input) in inputs {
            check_cancelled()?;
            if input.branch.is_none() || ignored(&input.member.path) {
                continue;
            }
            if input.branch == Some(MusicBranch::Album) {
                containers.entry(&input.album).or_default().push(path);
            }
            let (audio, proof) = match Unit::read(root, input, ignored) {
                Ok((digest, proof)) => (Some(digest), proof),
                Err(error) => (None, Err(error)),
            };
            let unit = match proof {
                Ok(unit) => Some(unit),
                Err(error) => {
                    failures.insert(path.clone(), Issue::read(&input.member.path, error)?);
                    None
                }
            };
            tracks.insert(path.as_str(), Track { input, audio, unit });
        }
        let mut albums = BTreeMap::new();
        for (name, members) in containers {
            check_cancelled()?;
            let evidence = available(
                name,
                Album::read(
                    root,
                    name,
                    members
                        .iter()
                        .map(|path| tracks[path].input.member.path.as_str()),
                    ignored,
                ),
            )?;
            albums.insert(name, AlbumTracks { members, evidence });
        }
        Ok(Self {
            tracks,
            albums,
            ignored,
        })
    }

    fn explicit_discs(&self, album: &AlbumTracks<'_>) -> Option<BTreeSet<u32>> {
        album
            .members
            .iter()
            .map(|path| self.tracks[path].release_track()?.disc())
            .collect()
    }

    fn current<'b>(
        &self,
        root: &Path,
        members: impl IntoIterator<Item = &'b str>,
        failures: &mut BTreeMap<String, Issue>,
    ) -> Result<bool> {
        let mut current = true;
        for path in members {
            check_cancelled()?;
            let track = &self.tracks[path];
            let Some(unit) = &track.unit else {
                current = false;
                continue;
            };
            let actual = &track.input.member.path;
            if let Err(error) = unit.verify(root, actual, self.ignored) {
                failures.insert(path.to_owned(), Issue::read(actual, error)?);
                current = false;
            }
        }
        Ok(current)
    }
}

fn available<T>(path: &str, proof: Result<T>) -> Result<Option<T>> {
    match proof {
        Ok(value) => Ok(Some(value)),
        Err(error) => {
            tracing::debug!(%error, %path, "archive album evidence could not be verified");
            Issue::read(path, error)?;
            Ok(None)
        }
    }
}

#[derive(Default)]
struct Copies<'a> {
    sources: Vec<&'a str>,
    targets: Vec<&'a str>,
}

fn compare_tracks(
    root: &Path,
    sources: &Observed<'_>,
    targets: &Observed<'_>,
    unobserved: &[Unobserved],
    result: &mut Comparison,
) -> Result<()> {
    let mut groups = BTreeMap::<&UnitKey, Copies<'_>>::new();
    // Full bytes include the tags. A lyric failure can only compete with
    // otherwise identical audio, even if the display metadata is the same.
    let incomplete: BTreeSet<_> = sources
        .tracks
        .values()
        .chain(targets.tracks.values())
        .filter(|track| track.input.branch == Some(MusicBranch::Track) && track.unit.is_none())
        .map(|track| track.audio)
        .chain(unobserved.iter().filter_map(|input| match input {
            Unobserved::Unknown(digest) => Some(*digest),
            Unobserved::Track(digest) => Some(Some(*digest)),
            Unobserved::Album(_) => None,
        }))
        .collect();
    let uncertain =
        |track: &Track<'_>| incomplete.contains(&None) || incomplete.contains(&track.audio);
    for (&path, track) in &sources.tracks {
        if track.input.branch == Some(MusicBranch::Track)
            && let Some(unit) = &track.unit
        {
            groups.entry(&unit.key).or_default().sources.push(path);
        }
    }
    for (&path, track) in &targets.tracks {
        if track.input.branch == Some(MusicBranch::Track) {
            if let Some(unit) = &track.unit {
                groups.entry(&unit.key).or_default().targets.push(path);
            }
            if uncertain(track) {
                result.issues.insert(path.to_owned(), UNVERIFIED);
            }
        }
    }
    for copies in groups.into_values() {
        match (copies.sources.as_slice(), copies.targets.as_slice()) {
            (&[source], &[target])
                if !sources.tracks[source].same_file(&targets.tracks[target]) =>
            {
                let verified = if uncertain(&targets.tracks[target]) {
                    false
                } else {
                    let source_current = sources.current(root, [source], &mut result.failures)?;
                    let target_current = targets.current(root, [target], &mut result.failures)?;
                    source_current && target_current
                };
                if verified {
                    result.pairs.insert(source.to_owned(), target.to_owned());
                    result
                        .stamps
                        .insert(source.to_owned(), sources.tracks[source].stamp(None)?);
                    result
                        .stamps
                        .insert(target.to_owned(), targets.tracks[target].stamp(None)?);
                    result.issues.remove(target);
                } else {
                    result.issues.insert(target.to_owned(), UNVERIFIED);
                }
            }
            ([], _) | ([_], [_]) => {}
            (_, targets) => set_issues(result, targets, AMBIGUOUS),
        }
    }
    Ok(())
}

fn set_issues(result: &mut Comparison, paths: &[&str], reason: &'static str) {
    for &path in paths {
        result.issues.insert(path.to_owned(), reason);
    }
}

fn album_keys<'a>(side: &Observed<'a>, members: &[&str]) -> BTreeSet<String> {
    members
        .iter()
        .filter_map(|path| side.tracks[path].release())
        .flat_map(|release| {
            [
                release.key(),
                format!("title:{}", release.normalized_title()),
            ]
        })
        .collect()
}

struct AlbumMatch<'a> {
    pairs: Pairs<'a>,
    peers: Vec<&'a str>,
    anchor: &'a str,
}

fn has_unobserved_album(
    side: &Observed<'_>,
    album: &AlbumTracks<'_>,
    missing: &[Unobserved],
) -> bool {
    missing.iter().any(|input| match input {
        Unobserved::Unknown(_) => true,
        Unobserved::Track(_) => false,
        Unobserved::Album(releases) => {
            releases.is_empty()
                || album
                    .members
                    .iter()
                    .filter_map(|path| side.tracks[path].release())
                    .any(|known| releases.iter().any(|unknown| unknown.same_release(known)))
        }
    })
}

fn compare_albums(
    root: &Path,
    sources: &Observed<'_>,
    targets: &Observed<'_>,
    merge_albums: bool,
    missing: &[Unobserved],
    result: &mut Comparison,
) -> Result<()> {
    let mut index = BTreeMap::<String, Vec<&str>>::new();
    for (&name, album) in &sources.albums {
        for key in album_keys(sources, &album.members) {
            index.entry(key).or_default().push(name);
        }
    }
    let mut matches = BTreeMap::<&str, Vec<(&str, AlbumMatch<'_>)>>::new();
    let mut used = BTreeMap::<&str, usize>::new();
    let mut unverified = BTreeSet::new();
    for (&target_name, target) in &targets.albums {
        check_cancelled()?;
        let candidates = album_keys(targets, &target.members)
            .iter()
            .filter_map(|key| index.get(key))
            .flatten()
            .copied()
            .collect::<BTreeSet<_>>();
        let mut issue = if has_unobserved_album(targets, target, missing) {
            UNVERIFIED
        } else {
            DIFFERENT
        };
        let mut proposals = Vec::new();
        for source_name in candidates {
            if source_name == target_name {
                continue;
            }
            let source = &sources.albums[source_name];
            // Record competition in both directions, even if this target
            // cannot itself be selected. Only a proven mismatch rules it out.
            match match_album(sources, source, targets, target, merge_albums) {
                Ok(proposal) => {
                    *used.entry(source_name).or_default() += 1;
                    proposals.push((source_name, proposal));
                }
                Err(DIFFERENT) => {}
                Err(AMBIGUOUS) => {
                    *used.entry(source_name).or_default() += 1;
                    issue = AMBIGUOUS;
                }
                Err(_) => {
                    unverified.insert(source_name);
                    if issue != AMBIGUOUS {
                        issue = UNVERIFIED;
                    }
                }
            }
        }
        if target.evidence.is_none()
            || target.members.iter().any(|path| {
                let track = &targets.tracks[path];
                track.unit.is_none() || track.release().is_none()
            })
        {
            issue = UNVERIFIED;
        }
        if proposals.len() > 1 {
            issue = AMBIGUOUS;
        }
        if proposals.len() == 1 && issue == DIFFERENT {
            matches.insert(target_name, proposals);
        } else {
            set_issues(result, &target.members, issue);
        }
    }
    for (target_name, mut proposals) in matches {
        let (source_name, proposal) = proposals.pop().expect("one candidate");
        let source = &sources.albums[source_name];
        let target = &targets.albums[target_name];
        if used[source_name] != 1 {
            set_issues(result, &target.members, AMBIGUOUS);
            continue;
        }
        if unverified.contains(source_name) || has_unobserved_album(sources, source, missing) {
            set_issues(result, &target.members, UNVERIFIED);
            continue;
        }
        let verified = |album: &AlbumTracks<'_>, name| {
            available(
                name,
                album
                    .evidence
                    .as_ref()
                    .expect("matched album evidence")
                    .verify(root, name, sources.ignored),
            )
        };
        let source_current =
            sources.current(root, source.members.iter().copied(), &mut result.failures)?;
        let target_current =
            targets.current(root, target.members.iter().copied(), &mut result.failures)?;
        if !source_current
            || !target_current
            || verified(source, source_name)?.is_none()
            || verified(target, target_name)?.is_none()
        {
            set_issues(result, &target.members, UNVERIFIED);
            continue;
        }
        let source_proof = source.evidence.as_ref().expect("matched album evidence");
        let target_proof = target.evidence.as_ref().expect("matched album evidence");
        for (source, target) in proposal.pairs {
            result.pairs.insert(source.to_owned(), target.to_owned());
            result.stamps.insert(
                source.to_owned(),
                sources.tracks[source].stamp(Some((source_name, source_proof)))?,
            );
            result.stamps.insert(
                target.to_owned(),
                targets.tracks[target].stamp(Some((target_name, target_proof)))?,
            );
            result.issues.remove(target);
        }
        if merge_albums {
            for target in proposal.peers {
                result
                    .peers
                    .insert(target.to_owned(), proposal.anchor.to_owned());
                result.issues.remove(target);
            }
        }
    }
    Ok(())
}

fn match_album<'a>(
    sources: &Observed<'a>,
    source: &AlbumTracks<'a>,
    targets: &Observed<'a>,
    target: &AlbumTracks<'a>,
    merge_albums: bool,
) -> std::result::Result<AlbumMatch<'a>, &'static str> {
    let tracks = |side: &Observed<'a>, members: &[&'a str]| {
        members
            .iter()
            .map(|&path| {
                let track = &side.tracks[path];
                Some((path, track.release()?.clone(), track.position()))
            })
            .collect::<Option<Vec<_>>>()
    };
    let left = tracks(sources, &source.members).ok_or(UNVERIFIED)?;
    let right = tracks(targets, &target.members).ok_or(UNVERIFIED)?;
    if !ReleaseIdentity::compatible_set(left.iter().chain(&right).map(|(_, release, _)| release)) {
        return Err(DIFFERENT);
    }
    if source.evidence.as_ref().ok_or(UNVERIFIED)?.contents
        != target.evidence.as_ref().ok_or(UNVERIFIED)?.contents
    {
        return Err(DIFFERENT);
    }
    let mut copies = BTreeMap::<&UnitKey, Copies<'_>>::new();
    for &(path, _, _) in &left {
        let unit = sources.tracks[path].unit.as_ref().ok_or(UNVERIFIED)?;
        copies.entry(&unit.key).or_default().sources.push(path);
    }
    for &(path, _, _) in &right {
        let unit = targets.tracks[path].unit.as_ref().ok_or(UNVERIFIED)?;
        copies.entry(&unit.key).or_default().targets.push(path);
    }
    // Explicit, disjoint disc numbers establish complementary album members.
    if merge_albums
        && let Some(left_discs) = sources.explicit_discs(source)
        && let Some(right_discs) = targets.explicit_discs(target)
        && left_discs.is_disjoint(&right_discs)
    {
        return Ok(AlbumMatch {
            pairs: Vec::new(),
            peers: target.members.clone(),
            anchor: source.members[0],
        });
    }
    let mut pairs = Vec::new();
    for slot in copies.into_values() {
        match (slot.sources.as_slice(), slot.targets.as_slice()) {
            ([], _) | (_, []) => {}
            (&[source], &[target]) => {
                if sources.tracks[source].same_file(&targets.tracks[target]) {
                    return Err(AMBIGUOUS);
                }
                pairs.push((source, target));
            }
            _ => return Err(AMBIGUOUS),
        }
    }
    if pairs.is_empty() {
        return Err(DIFFERENT);
    }
    // Equal content establishes a common member. Disagreeing content in the
    // same numbered slot prevents an album mapping. Unnumbered extras are
    // identifiable as a subset only when every member on one side matched.
    let left_paired: BTreeSet<_> = pairs.iter().map(|(path, _)| *path).collect();
    let right_paired: BTreeSet<_> = pairs.iter().map(|(_, path)| *path).collect();
    let left_extra: Vec<_> = left
        .iter()
        .filter(|(path, _, _)| !left_paired.contains(path))
        .collect();
    let right_extra: Vec<_> = right
        .iter()
        .filter(|(path, _, _)| !right_paired.contains(path))
        .collect();
    if !left_extra.is_empty()
        && !right_extra.is_empty()
        && left_extra
            .iter()
            .chain(&right_extra)
            .any(|(_, _, position)| position.is_none())
    {
        return Err(UNVERIFIED);
    }
    let left_positions: BTreeSet<_> = left
        .iter()
        .filter_map(|(_, _, position)| *position)
        .collect();
    let right_positions: BTreeSet<_> = right
        .iter()
        .filter_map(|(_, _, position)| *position)
        .collect();
    if left_extra
        .iter()
        .filter_map(|(_, _, position)| *position)
        .any(|p| right_positions.contains(&p))
        || right_extra
            .iter()
            .filter_map(|(_, _, position)| *position)
            .any(|p| left_positions.contains(&p))
    {
        return Err(DIFFERENT);
    }
    pairs.sort_unstable();
    let anchor = left_extra
        .first()
        .map(|(path, _, _)| *path)
        .unwrap_or_else(|| pairs[0].0);
    let peers = right_extra.into_iter().map(|(path, _, _)| *path).collect();
    Ok(AlbumMatch {
        pairs,
        peers,
        anchor,
    })
}

#[cfg(test)]
mod tests;
