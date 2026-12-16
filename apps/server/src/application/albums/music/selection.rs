use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};

use super::{
    Application, Assignment, Input, Job, JobItem, MusicRun, content, failures::Issue, strict, wait,
};
use crate::{
    application::queue,
    domain::{
        diagnostics::{
            ArchiveSelectionDifference, ArchiveSelectionPeer, ArchiveSelectionRejection,
            ArchiveSelectionReport,
        },
        duplicates::matching::{ArchiveIdentity, ArchiveMismatch, Candidate, archive_evidence},
        jobs::ItemStatus,
        organization::{
            ArchiveOutput, LoserDisposition, MusicArchiveOptions, MusicBranch, UnitStrategy,
            archive_selection, music_releases, normalize, normalized_artist,
        },
        quality::AudioQualityReason,
    },
    infrastructure::{audio::duplicates as audio, discovery, filesystem::FileIdentity},
};

#[derive(Default)]
pub(super) struct Selections {
    winners: BTreeMap<String, Cohort>,
    losers: HashMap<String, String>,
    withheld: BTreeMap<String, Issue>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Selection(Box<Cohort>),
    Withheld(Issue),
}

#[derive(Serialize, Deserialize)]
struct Cohort {
    report: ArchiveSelectionReport,
    stamps: BTreeMap<String, Stamp>,
    content: Option<content::Plan>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Stamp {
    path: String,
    file_id: Option<String>,
    identity: String,
    version: String,
    changed: (i64, i64),
    file: FileIdentity,
    contents: Option<String>,
}

impl Stamp {
    fn new(input: &Input) -> Self {
        let observation = &input.member.observed;
        Self {
            path: input.member.path.clone(),
            file_id: input.member.file_id.clone(),
            identity: observation.identity.clone(),
            version: observation.version.clone(),
            changed: observation.changed,
            file: input.member.identity.clone(),
            contents: None,
        }
    }

    fn matches(&self, input: &Input) -> bool {
        let observation = &input.member.observed;
        self.identity == observation.identity
            && self.version == observation.version
            && self.changed == observation.changed
    }

    fn current(&self, root: &std::path::Path, ignored: &dyn Fn(&str) -> bool) -> Result<bool> {
        let observation = discovery::observe_file(root, &self.path, &self.file)?;
        if self.identity != observation.identity
            || self.version != observation.version
            || self.changed != observation.changed
        {
            return Ok(false);
        }
        self.contents.as_ref().map_or(Ok(true), |contents| {
            Ok(strict::stamp_in_scope(root, &self.path, None, ignored)? == *contents)
        })
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Slot {
    Album(String, u32, u32),
    Track(String, u32, u32),
    Single(String, String),
}

fn rejection_reason(reason: ArchiveMismatch) -> &'static str {
    match reason {
        ArchiveMismatch::UnverifiedRelease => "unverified_release",
        ArchiveMismatch::UnverifiedAudio => "unverified_audio",
        ArchiveMismatch::DifferentRelease => "different_release",
        ArchiveMismatch::TrackIdentity => "track_identity",
        ArchiveMismatch::FingerprintUnavailable => "fingerprint_unavailable",
        ArchiveMismatch::DifferentAudio => "different_audio",
    }
}

struct Inspection {
    audio: Option<Candidate>,
    evidence: Result<Assets, Issue>,
}

struct Assets {
    contents: String,
    link: Option<strict::LinkEvidence>,
    merge: Option<content::Observed>,
}

fn link_differences(
    path: &str,
    winner: &Assets,
    other: &Assets,
) -> Vec<ArchiveSelectionDifference> {
    let first = winner.link.as_ref().expect("link winner evidence");
    let second = other.link.as_ref().expect("link candidate evidence");
    [
        ("tags", !first.metadata.same_tags(&second.metadata)),
        ("cover", !first.metadata.same_pictures(&second.metadata)),
        (
            "lyrics",
            first.sidecars != second.sidecars || !first.metadata.same_lyrics(&second.metadata),
        ),
    ]
    .into_iter()
    .filter(|(_, differs)| *differs)
    .map(|(difference, _)| ArchiveSelectionDifference {
        path: path.to_owned(),
        difference: difference.into(),
    })
    .collect()
}

fn identity(input: &Input) -> ArchiveIdentity<'_> {
    let (Some(release), Some(cache)) = (&input.release, &input.member.media.cache) else {
        return if input.branch == Some(MusicBranch::Track)
            && input
                .member
                .media
                .album
                .as_deref()
                .is_none_or(|name| name.trim().is_empty())
        {
            ArchiveIdentity::Single
        } else {
            ArchiveIdentity::Unverified
        };
    };
    let Ok(tracks) = music_releases(&cache.albums) else {
        return ArchiveIdentity::Unverified;
    };
    let Some(track) = tracks
        .iter()
        .find(|track| track.slot() == input.member.slot)
    else {
        return ArchiveIdentity::Unverified;
    };
    if !release.usable() {
        return ArchiveIdentity::Unverified;
    }
    ArchiveIdentity::VerifiedRelease {
        release,
        disc: track.disc().or_else(|| (!track.multi_disc()).then_some(1)),
        track: track.track(),
    }
}

fn keeps_all_releases(winner: &Input, loser: &Input) -> bool {
    let releases = |input: &Input| {
        let tags = &input.member.media.cache.as_ref()?.albums;
        let tracks = music_releases(tags).ok()?;
        Some(tracks)
    };
    // Unalbum tracks are compared by title, artist, duration and audio. For
    // album-tagged inputs every alternate slot needs its own retained member.
    if matches!(identity(loser), ArchiveIdentity::Single) {
        return true;
    }
    let (Some(kept), Some(other)) = (releases(winner), releases(loser)) else {
        return false;
    };
    other.iter().all(|track| {
        kept.iter().any(|candidate| {
            track.release().same_release(candidate.release())
                && track.disc() == candidate.disc()
                && track.track() == candidate.track()
        })
    })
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

async fn inspect(
    app: &Application,
    input: Arc<Input>,
    job: &Job,
    output: ArchiveOutput,
    strategy: UnitStrategy,
) -> Result<Inspection> {
    let _permit = app.queue.active_slot().await?;
    let root = app.root.clone();
    let ignored = job.output_ignore();
    let path = input.member.path.clone();
    let result = queue::interruptible(queue::spawn_publication(move || {
        let member = &input.member;
        let before = discovery::observe_file(&root, &member.path, &member.identity)?;
        ensure!(before == member.observed, discovery::ReadChanged);
        let mut read = audio::inspect(&root, &member.path, true)?;
        let audio = Candidate {
            file: read.file,
            bytes: read.bytes,
            pcm: read.pcm,
            fingerprint: read.fingerprint,
            modified_nanos: read.modified_nanos,
        };
        let evidence = (|| {
            if !audio.quality().decodable {
                return Err(read
                    .diagnostics
                    .drain(..)
                    .find(|(stage, _)| {
                        *stage != crate::domain::diagnostics::FileErrorStage::Fingerprint
                    })
                    .map(|(_, error)| error)
                    .unwrap_or_else(|| anyhow::anyhow!("Audio quality could not be verified")));
            }
            let (contents, link) = if output == ArchiveOutput::Link {
                let (stamp, evidence) = strict::LinkEvidence::read(&root, &input, &ignored)?
                    .context("Archive link metadata could not be verified")?;
                (stamp, Some(evidence))
            } else {
                (
                    strict::stamp_in_scope(&root, &member.path, None, &ignored)?,
                    None,
                )
            };
            let merge = (strategy == UnitStrategy::Merge)
                .then(|| {
                    content::Observed::read(
                        &root,
                        &member.path,
                        &member.identity,
                        &member.observed,
                        &ignored,
                    )
                })
                .transpose()?;
            Ok(Assets {
                contents,
                link,
                merge,
            })
        })();
        ensure!(
            read.identity == member.identity
                && discovery::observe_file(&root, &member.path, &member.identity)? == before,
            discovery::ReadChanged
        );
        anyhow::Ok((audio, evidence))
    }))
    .await??;
    let (audio, evidence) = match result {
        Ok((audio, evidence)) => (Some(audio), evidence),
        Err(error) => (None, Err(error)),
    };
    Ok(Inspection {
        audio,
        evidence: match evidence {
            Ok(assets) => Ok(assets),
            Err(error) => Err(Issue::read(&path, error)?),
        },
    })
}

fn could_compete(
    input: &Input,
    audio: &Candidate,
    other: &Input,
    other_audio: Option<&Candidate>,
    keep_other: bool,
) -> bool {
    other_audio.is_none_or(|candidate| {
        if keep_other && ranks_above_without_lyrics(audio, candidate) {
            return false;
        }
        !matches!(
            archive_evidence(audio, identity(input), candidate, identity(other)),
            Err(ArchiveMismatch::DifferentAudio
                | ArchiveMismatch::DifferentRelease
                | ArchiveMismatch::TrackIdentity)
        )
    })
}

pub(super) fn ranks_above_without_lyrics(audio: &Candidate, other: &Candidate) -> bool {
    let (audio, other) = (audio.quality(), other.quality());
    let (order, reason) = audio.compare(&other);
    // Both reads must establish decodable audio. Neither the missing lyric
    // nor an arbitrary tie-break can resolve a withheld decision.
    audio.decodable
        && other.decodable
        && order.is_gt()
        && !matches!(
            reason,
            AudioQualityReason::ValidLyrics | AudioQualityReason::StableOrder
        )
}

impl Selections {
    fn load(rows: Vec<(String, String)>) -> Result<Self> {
        let mut result = Self::default();
        for (path, payload) in rows {
            if path.is_empty() {
                continue;
            }
            let cohort = match serde_json::from_str(&payload)? {
                Decision::Selection(cohort) => *cohort,
                Decision::Withheld(issue) => {
                    result.withheld.insert(path, issue);
                    continue;
                }
            };
            result.losers.extend(
                cohort
                    .report
                    .candidates
                    .iter()
                    .map(|peer| (peer.path.clone(), path.clone())),
            );
            result.winners.insert(path, cohort);
        }
        Ok(result)
    }

    pub(super) fn report(&self, path: &str) -> Option<ArchiveSelectionReport> {
        self.winners.get(path).map(|group| group.report.clone())
    }

    pub(super) fn content(&self, path: &str) -> Option<content::Plan> {
        self.winners.get(path)?.content.clone()
    }

    pub(super) fn matches_winner(&self, path: &str, input: &Input) -> bool {
        self.winners
            .get(path)
            .is_none_or(|group| group.stamps[path].matches(input))
    }

    pub(super) fn issue(&self, path: &str) -> Option<&Issue> {
        self.withheld.get(path)
    }

    pub(super) fn stamps(&self, winner: &str) -> Vec<Stamp> {
        self.winners
            .get(winner)
            .map(|group| group.stamps.values().cloned().collect())
            .unwrap_or_default()
    }
}

pub(super) async fn check_stamps(
    app: &Application,
    job: &Job,
    winner: &str,
    stamps: &[Stamp],
) -> Result<Vec<String>> {
    if stamps.is_empty() {
        return Ok(vec![]);
    }
    let root = app.root.clone();
    let stamps = stamps.to_vec();
    let ignored = job.output_ignore();
    let changed = queue::interruptible(queue::spawn_publication(move || {
        stamps
            .into_iter()
            .filter(|stamp| !stamp.current(&root, &ignored).unwrap_or(false))
            .collect::<Vec<_>>()
    }))
    .await??;
    let mut invalid = Vec::new();
    for stamp in changed {
        if !app
            .archive_loser_disposed(job, winner, &stamp.path, &stamp.file)
            .await?
        {
            invalid.push(stamp.path);
        }
    }
    Ok(invalid)
}

impl MusicRun {
    pub(super) async fn selection_current(
        &self,
        app: &Application,
        job: &Job,
        winner: &str,
    ) -> Result<Vec<String>> {
        check_stamps(app, job, winner, &self.selections.stamps(winner)).await
    }
    pub(super) async fn freeze_selections(&mut self, app: &Application, job: &Job) -> Result<()> {
        let options = job.archive_music.as_ref().expect("archive job");
        if [MusicBranch::Album, MusicBranch::Track]
            .into_iter()
            .all(|branch| {
                options
                    .unit_selection(branch)
                    .is_none_or(|s| s.strategy == UnitStrategy::Independent)
            })
        {
            return Ok(());
        }
        let mut rows = app.store.archive_selections(&job.id).await?;
        if rows.is_empty() {
            rows = self
                .inspect_selections(app, job, options)
                .await?
                .into_iter()
                .map(|(path, decision)| Ok((path, serde_json::to_string(&decision)?)))
                .collect::<Result<_>>()?;
            queue::check_cancelled()?;
            app.store.save_archive_selections(&job.id, &rows).await?;
            rows = app.store.archive_selections(&job.id).await?;
        }
        self.selections = Selections::load(rows)?;
        self.capture_contributions(app, job).await?;
        let mut state = self.state.lock().unwrap();
        for path in self.selections.losers.keys() {
            if let Some(input) = state.inputs.get(path).cloned() {
                state.graph.finish(path, Some(&input));
            }
        }
        Ok(())
    }

    async fn capture_contributions(&self, app: &Application, job: &Job) -> Result<()> {
        use crate::application::sidecars::ContributionPeer;

        let peers = {
            let state = self.state.lock().unwrap();
            self.selections
                .losers
                .iter()
                .filter_map(|(name, winner)| {
                    let input = state.inputs.get(name)?;
                    (input.branch == Some(MusicBranch::Album)
                        && self.selections.winners[winner].stamps[name].matches(input))
                    .then_some((winner.as_str(), input.clone()))
                })
                .collect::<Vec<_>>()
        };
        let contributions = peers
            .iter()
            .map(|(winner, input)| ContributionPeer {
                directory: &input.album,
                winner,
                member: &input.member,
            })
            .collect::<Vec<_>>();
        app.capture_album_contributions(job, &contributions).await
    }

    async fn inspect_selections(
        &self,
        app: &Application,
        job: &Job,
        options: &MusicArchiveOptions,
    ) -> Result<BTreeMap<String, Decision>> {
        let mut rows = BTreeMap::new();
        let synchronized = self.album_metadata(app, job, options, &mut rows).await?;
        let buckets = {
            let state = self.state.lock().unwrap();
            let mut buckets = BTreeMap::<Slot, Vec<(String, Arc<Input>)>>::new();
            for (name, input) in &state.inputs {
                if !rows.contains_key(name)
                    && let Some(key) = slot(input, state.assignments.get(name), options)
                {
                    buckets
                        .entry(key)
                        .or_default()
                        .push((name.clone(), input.clone()));
                }
            }
            buckets
        };
        for members in buckets.into_values().filter(|members| members.len() > 1) {
            queue::check_cancelled()?;
            let branch = members[0].1.branch.expect("routed archive bucket");
            let selection = options.unit_selection(branch).expect("active archive rule");
            let strategy = selection.strategy;
            let keep_other =
                strategy == UnitStrategy::Best && selection.disposition == LoserDisposition::Keep;
            let (output, destination, preference) = match branch {
                MusicBranch::Album => {
                    let rule = options.albums.as_ref().expect("album rule");
                    (
                        rule.output,
                        rule.destination.as_deref(),
                        Some(rule.album_metadata_preference),
                    )
                }
                MusicBranch::Track => {
                    let rule = options.tracks.as_ref().expect("track rule");
                    (rule.output, rule.destination.as_deref(), None)
                }
            };
            let reads = stream::iter(members)
                .map(|(path, input)| async move {
                    let evidence = inspect(app, input.clone(), job, output, strategy).await?;
                    anyhow::Ok((path, input, evidence))
                })
                .buffered(queue::ACTIVE_FILES);
            tokio::pin!(reads);
            let mut available = Vec::new();
            let mut unavailable = Vec::new();
            while let Some(entry) = reads.next().await {
                let (path, input, read) = entry?;
                match read.evidence {
                    Ok(assets) => {
                        available.push((path, input, read.audio.expect("verified audio"), assets))
                    }
                    Err(issue) => {
                        rows.insert(path.clone(), Decision::Withheld(issue));
                        unavailable.push((path, input, read.audio));
                    }
                }
                app.telemetry.advance_progress(&job.id, 1);
            }
            let mut observed = Vec::new();
            for entry in available {
                let (name, input, audio, _) = &entry;
                let blockers = unavailable
                    .iter()
                    .filter(|(_, other, read)| {
                        could_compete(input, audio, other, read.as_ref(), keep_other)
                    })
                    .map(|(path, _, _)| path.clone())
                    .collect::<Vec<_>>();
                if blockers.is_empty() {
                    observed.push(entry);
                } else {
                    rows.insert(name.clone(), Decision::Withheld(Issue::blocked(blockers)));
                }
            }
            while observed.len() > 1 {
                let lyrics = observed
                    .iter()
                    .map(|entry| {
                        entry
                            .3
                            .merge
                            .as_ref()
                            .map(content::Observed::lyrics)
                            .unwrap_or_default()
                    })
                    .collect::<Vec<_>>();
                let candidates = observed
                    .iter()
                    .enumerate()
                    .map(|(index, (_, input, audio, assets))| match &assets.merge {
                        Some(assets) => assets.candidate(audio, identity(input), &lyrics[index]),
                        None => archive_selection::ArchiveCandidate::new(audio, identity(input)),
                    })
                    .collect::<Vec<_>>();
                let in_target = |index: usize| {
                    destination.is_some_and(|destination| {
                        std::path::Path::new(&observed[index].1.member.path)
                            .starts_with(destination)
                    })
                };
                let target = (0..observed.len()).find(|&index| in_target(index));
                let source_priority = (0..observed.len())
                    .filter(|&index| !in_target(index))
                    .collect::<Vec<_>>();
                let mode = if strategy == UnitStrategy::Merge {
                    archive_selection::SelectionMode::Merge {
                        target,
                        metadata_priority: if preference
                            == Some(crate::domain::organization::MetadataPreference::Source)
                        {
                            &source_priority
                        } else {
                            &[]
                        },
                    }
                } else {
                    archive_selection::SelectionMode::Best
                };
                let decision = archive_selection::select(&candidates, mode)
                    .expect("nonempty archive candidates");
                let name = &observed[decision.winner].0;
                let peers = decision
                    .peers
                    .iter()
                    .filter_map(|peer| {
                        Some(ArchiveSelectionPeer {
                            path: observed[peer.candidate].0.clone(),
                            evidence: peer.evidence.ok()?,
                        })
                    })
                    .collect::<Vec<_>>();
                let fingerprint_unavailable =
                    decision.fingerprint_degradation.iter().any(Option::is_some);
                let rejected = decision
                    .peers
                    .iter()
                    .filter_map(|peer| {
                        let rejected = peer.evidence.err()?;
                        Some(ArchiveSelectionRejection {
                            path: observed[peer.candidate].0.clone(),
                            reason: rejection_reason(rejected.reason).into(),
                        })
                    })
                    .collect::<Vec<_>>();
                if !peers.is_empty() || fingerprint_unavailable || !rejected.is_empty() {
                    let make_stamp = |index: usize| {
                        let (_, input, _, assets) = &observed[index];
                        let mut stamp = Stamp::new(input);
                        stamp.contents = Some(assets.contents.clone());
                        stamp
                    };
                    let mut stamps = BTreeMap::from([(name.clone(), make_stamp(decision.winner))]);
                    for peer in &decision.peers {
                        if peer.evidence.is_ok() {
                            let path = &observed[peer.candidate].0;
                            stamps.insert(path.clone(), make_stamp(peer.candidate));
                        }
                    }
                    let observed_assets = observed
                        .iter()
                        .map(|entry| entry.3.merge.as_ref())
                        .collect::<Option<Vec<_>>>();
                    let content = content::Plan::prepare(
                        output,
                        &observed[decision.winner].1.member,
                        observed_assets.as_deref().map(|assets| (&decision, assets)),
                        synchronized.get(name).map(|album| album.as_ref()),
                    )?;
                    let contributions = content
                        .as_ref()
                        .map(|plan| plan.contributions().clone())
                        .unwrap_or_default();
                    let unapplied = if output == ArchiveOutput::Link {
                        decision
                            .peers
                            .iter()
                            .filter(|peer| peer.evidence.is_ok())
                            .flat_map(|peer| {
                                link_differences(
                                    &observed[peer.candidate].0,
                                    &observed[decision.winner].3,
                                    &observed[peer.candidate].3,
                                )
                            })
                            .collect()
                    } else {
                        vec![]
                    };
                    let cohort = Cohort {
                        report: ArchiveSelectionReport {
                            winner: name.clone(),
                            quality: decision.reason,
                            candidates: peers,
                            fingerprint_unavailable,
                            contributions,
                            rejected,
                            unapplied,
                        },
                        stamps,
                        content,
                    };
                    rows.insert(name.clone(), Decision::Selection(Box::new(cohort)));
                }
                let mut index = 0;
                observed.retain(|_| {
                    let keep = index != decision.winner
                        && !decision
                            .peers
                            .iter()
                            .any(|peer| peer.candidate == index && peer.evidence.is_ok());
                    index += 1;
                    keep
                });
            }
        }
        if !synchronized.is_empty() {
            let mut represented = std::collections::HashSet::new();
            for (name, decision) in &rows {
                represented.insert(name.clone());
                if let Decision::Selection(group) = decision {
                    represented
                        .extend(group.report.candidates.iter().map(|peer| peer.path.clone()));
                }
            }
            let inputs = self.state.lock().unwrap().inputs.clone();
            let output = options.albums.as_ref().expect("album rule").output;
            for (name, metadata) in synchronized {
                if represented.contains(&name) {
                    continue;
                }
                let input = &inputs[&name];
                let Some(plan) =
                    content::Plan::prepare(output, &input.member, None, Some(&metadata))?
                else {
                    continue;
                };
                let cohort = Cohort {
                    report: ArchiveSelectionReport {
                        winner: name.clone(),
                        quality: None,
                        candidates: vec![],
                        fingerprint_unavailable: false,
                        contributions: plan.contributions().clone(),
                        rejected: vec![],
                        unapplied: vec![],
                    },
                    stamps: BTreeMap::from([(name.clone(), Stamp::new(input))]),
                    content: Some(plan),
                };
                rows.insert(name, Decision::Selection(Box::new(cohort)));
            }
        }
        Ok(rows)
    }

    async fn album_metadata(
        &self,
        app: &Application,
        job: &Job,
        options: &MusicArchiveOptions,
        rows: &mut BTreeMap<String, Decision>,
    ) -> Result<BTreeMap<String, Arc<content::AlbumMetadata>>> {
        let Some(rule) = options
            .albums
            .as_ref()
            .filter(|rule| rule.unify_album_metadata)
        else {
            return Ok(BTreeMap::new());
        };
        let editions = {
            let state = self.state.lock().unwrap();
            let mut editions = BTreeMap::new();
            for assignment in state.assignments.values() {
                if let Assignment::Album(edition) = assignment
                    && let Some((name, _)) = edition.members.first()
                {
                    editions
                        .entry(name.clone())
                        .or_insert_with(|| edition.clone());
                }
            }
            editions
        };
        let mut synchronized = BTreeMap::new();
        let destination = rule.destination.as_deref().unwrap_or_default();
        for edition in editions.into_values() {
            queue::check_cancelled()?;
            let (targets, sources): (Vec<_>, Vec<_>) = edition
                .members
                .iter()
                .map(|(_, input)| &input.member)
                .partition(|member| {
                    !std::path::Path::new(&member.path).starts_with(&job.directory)
                        && std::path::Path::new(&member.path).starts_with(destination)
                });
            let metadata = match Box::pin(content::AlbumMetadata::prepare(
                app, job, rule, &targets, &sources,
            ))
            .await?
            {
                content::Prepared::Ready(metadata) => metadata,
                content::Prepared::Unavailable(path, issue) => {
                    let root = edition
                        .members
                        .iter()
                        .find(|(_, input)| input.member.path == path)
                        .map_or(path.as_str(), |(name, _)| name);
                    for (name, _) in &edition.members {
                        let issue = if name == root {
                            issue.clone()
                        } else {
                            Issue::blocked(vec![root.to_owned()])
                        };
                        rows.insert(name.clone(), Decision::Withheld(issue));
                    }
                    continue;
                }
                content::Prepared::Inapplicable => continue,
            };
            synchronized.extend(
                edition
                    .members
                    .iter()
                    .map(|(name, _)| (name.clone(), metadata.clone())),
            );
        }
        Ok(synchronized)
    }

    pub(in crate::application) async fn record_other_copy(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
    ) -> Result<bool> {
        use super::disposition::Outcome;

        let Some(name) = self.selections.losers.get(original) else {
            return Ok(false);
        };
        let group = &self.selections.winners[name];
        if !app.store.has_input_item(&job.id, name).await? {
            return Err(wait());
        }
        let saved = &group.stamps[original];
        if app.store.has_input_item(&job.id, original).await? {
            super::disposition::acknowledge(app, job, name, &saved.path).await?;
            return Ok(true);
        }
        let outcome = super::disposition::outcome(app, job, name, &saved.path).await?;
        if outcome == Outcome::Pending {
            return Err(wait());
        }
        put_other_copy(app, job, original, group, outcome).await?;
        super::disposition::acknowledge(app, job, name, &saved.path).await?;
        Ok(true)
    }

    pub(super) async fn prepare_disposition(
        &self,
        app: &Application,
        job: &Job,
        original: &str,
        input: &Input,
    ) -> Result<Option<super::disposition::Plan>> {
        use super::disposition::{Plan, VerifiedUnit};
        use crate::domain::organization::LoserDisposition;

        let Some(group) = self.selections.winners.get(original) else {
            return Ok(None);
        };
        if group.report.candidates.is_empty() {
            return Ok(None);
        }
        let options = job.archive_music.as_ref().expect("archive job");
        let Some(branch) = input.branch else {
            return Ok(None);
        };
        let selection = options
            .unit_selection(branch)
            .expect("active archive rule")
            .clone();
        let output = match branch {
            MusicBranch::Album => options.albums.as_ref().expect("active album rule").output,
            MusicBranch::Track => options.tracks.as_ref().expect("active track rule").output,
        };
        if output != ArchiveOutput::Move || selection.disposition == LoserDisposition::Keep {
            return Ok(None);
        }
        let members = {
            let state = self.state.lock().unwrap();
            group
                .report
                .candidates
                .iter()
                .filter_map(|peer| {
                    let member = state.inputs.get(&peer.path)?;
                    if selection.disposition == LoserDisposition::Delete
                        && (!keeps_all_releases(input, member)
                            || group
                                .content
                                .as_ref()
                                .is_some_and(|plan| plan.protects(&member.member.path)))
                    {
                        return None;
                    }
                    group.stamps[&peer.path]
                        .matches(member)
                        .then_some(member.clone())
                })
                .collect::<Vec<_>>()
        };
        if !group.stamps[original].matches(input) {
            return Ok(None);
        }
        let root = app.root.clone();
        let winner = input.member.clone();
        tokio::task::spawn_blocking(move || {
            let Some(winner) =
                VerifiedUnit::capture(&root, &winner.path, &winner.identity, &winner.observed)?
            else {
                return Ok(None);
            };
            let mut losers = Vec::new();
            for candidate in members {
                let member = &candidate.member;
                if let Some(loser) =
                    VerifiedUnit::capture(&root, &member.path, &member.identity, &member.observed)?
                {
                    losers.push(loser);
                }
            }
            Ok(Plan::new(output, &selection, winner, losers))
        })
        .await?
    }
}

async fn put_other_copy(
    app: &Application,
    job: &Job,
    original: &str,
    group: &Cohort,
    outcome: super::disposition::Outcome,
) -> Result<()> {
    use super::disposition::Outcome;

    let saved = &group.stamps[original];
    let (path, status, mut reason, mut file_id) = match &outcome {
        Outcome::Pending => return Err(wait()),
        Outcome::Kept => (
            saved.path.clone(),
            ItemStatus::Skipped,
            "archive_other_copy",
            saved.file_id.as_deref(),
        ),
        Outcome::Protected(_) => (
            saved.path.clone(),
            ItemStatus::Skipped,
            "automation_ignored",
            saved.file_id.as_deref(),
        ),
        Outcome::Moved(path) => (
            path.clone(),
            ItemStatus::Updated,
            "archive_copy_moved",
            saved.file_id.as_deref(),
        ),
        Outcome::Deleted => (
            saved.path.clone(),
            ItemStatus::Updated,
            "archive_copy_deleted",
            None,
        ),
    };
    let mut failed_evidence = None;
    if status == ItemStatus::Skipped {
        let root = app.root.clone();
        let stamp = saved.clone();
        let ignored = job.output_ignore();
        let current = queue::interruptible(queue::spawn_publication(move || {
            stamp.current(&root, &ignored)
        }))
        .await??;
        match current {
            Ok(true) => {}
            Err(error) if error.is::<crate::infrastructure::filesystem::lyrics::Conflict>() => {
                failed_evidence = Some(Issue::read(&saved.path, error)?);
            }
            _ => {
                reason = "archive_selection_changed";
                file_id = None;
            }
        }
    }
    let winner_succeeded = app
        .store
        .archive_disposition_winner(&job.id, &group.report.winner)
        .await?
        .is_some_and(|(_, status, pending)| {
            !pending && matches!(status.as_str(), "updated" | "unchanged")
        });
    let mut item = if let Some(issue) = failed_evidence {
        issue.item(path)
    } else if reason == "archive_other_copy" && !winner_succeeded {
        Issue::blocked(vec![group.report.winner.clone()]).item(path)
    } else {
        let mut item = JobItem::failed(path, reason);
        item.status = status;
        item
    };
    if let Outcome::Protected(issue) = outcome {
        item = item.with_file_error(issue.stage, issue.message);
    }
    let mut report = group.report.clone();
    if !winner_succeeded {
        report.contributions.clear();
    }
    item.details
        .get_or_insert_with(Box::default)
        .archive_selection = Some(report);
    app.put_observed_item(&job.id, original, file_id, item)
        .await
}

pub(super) async fn repair_other_copy(
    app: &Application,
    job: &Job,
    winner: &str,
    source: &str,
    outcome: super::disposition::Outcome,
) -> Result<()> {
    let payload = app
        .store
        .archived_selection(&job.id, winner)
        .await?
        .context("missing frozen archive selection for disposition repair")?;
    let Decision::Selection(group) = serde_json::from_str(&payload)? else {
        anyhow::bail!("disposition repair requires a frozen archive winner");
    };
    let peer = group
        .report
        .candidates
        .iter()
        .find(|peer| {
            group
                .stamps
                .get(&peer.path)
                .is_some_and(|saved| saved.path == source)
        })
        .context("missing frozen loser for disposition repair")?;
    put_other_copy(app, job, &peer.path, &group, outcome).await
}
