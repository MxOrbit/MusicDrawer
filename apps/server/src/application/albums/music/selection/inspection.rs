use std::{collections::BTreeMap, sync::Arc};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize};

use super::{
    Application, Cohort, Decision, Input, Issue, Job, Stamp, content, grouping::Group, identity,
    queue, ranks_above_without_lyrics, strict,
};
use crate::{
    application::albums::music::checkpoints::input_version,
    domain::{
        diagnostics::{
            ArchiveSelectionDifference, ArchiveSelectionPeer, ArchiveSelectionRejection,
            ArchiveSelectionReport,
        },
        duplicates::{
            DuplicateFile,
            matching::{ArchiveMismatch, Candidate, archive_evidence},
        },
        organization::{
            ArchiveOutput, LoserDisposition, MusicArchiveOptions, MusicBranch, UnitStrategy,
            archive_selection,
        },
    },
    infrastructure::{audio::duplicates as audio, discovery, storage::ArchiveCheckpoint},
};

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

const AUDIO_STAGE: &str = "selection_audio";

#[derive(Deserialize, Serialize)]
#[serde(remote = "Candidate")]
struct CandidateFields {
    file: DuplicateFile,
    bytes: String,
    pcm: Option<String>,
    fingerprint: Option<Vec<u32>>,
    modified_nanos: i128,
}

#[derive(Deserialize, Serialize)]
struct AudioFeatures(#[serde(with = "CandidateFields")] Candidate);

async fn inspect(
    app: &Application,
    original: &str,
    input: Arc<Input>,
    job: &Job,
    output: ArchiveOutput,
    strategy: UnitStrategy,
    version: Option<&str>,
) -> Result<Inspection> {
    let key_version = version.map(|version| format!("{version}/{}", input.member.path));
    let cached: Option<AudioFeatures> = if let Some(version) = &key_version {
        app.store
            .archive_checkpoint(&job.id, AUDIO_STAGE, original)
            .await?
            .filter(|row| row.version == *version)
            .map(|row| serde_json::from_str(&row.payload))
            .transpose()?
    } else {
        None
    };
    let needs_decode = cached.is_none();
    let expected_version = version.map(str::to_owned);
    let _permit = app.queue.active_slot().await?;
    let root = app.root.clone();
    let ignored = job.output_ignore();
    let path = input.member.path.clone();
    let result = queue::interruptible(queue::spawn_publication(move || {
        let member = &input.member;
        let before = discovery::observe_file(&root, &member.path, &member.identity)?;
        ensure!(before == member.observed, discovery::ReadChanged);
        let (features, diagnostics) = if let Some(cached) = cached {
            (cached, Vec::new())
        } else {
            let read = audio::inspect(&root, &member.path, true)?;
            ensure!(read.identity == member.identity, discovery::ReadChanged);
            (
                AudioFeatures(Candidate {
                    file: read.file,
                    bytes: read.bytes,
                    pcm: read.pcm,
                    fingerprint: read.fingerprint,
                    modified_nanos: read.modified_nanos,
                }),
                read.diagnostics,
            )
        };
        let evidence = (|| {
            if !features.0.quality().decodable {
                return Err(diagnostics
                    .into_iter()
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
            discovery::observe_file(&root, &member.path, &member.identity)? == before,
            discovery::ReadChanged
        );
        if let Some(version) = expected_version {
            ensure!(
                input_version(&root, &input, &ignored)? == version,
                discovery::ReadChanged
            );
        }
        anyhow::Ok((features, evidence))
    }))
    .await??;
    drop(_permit);
    let (audio, evidence) = match result {
        Ok((features, evidence)) => {
            if needs_decode {
                tracing::trace!(job = %job.id, path = original, "decoded archive candidate");
                if evidence.is_ok()
                    && let Some(version) = key_version
                {
                    let row = ArchiveCheckpoint {
                        key: original.to_owned(),
                        version,
                        payload: serde_json::to_string(&features)?,
                    };
                    app.store
                        .save_archive_checkpoint_page(&job.id, AUDIO_STAGE, &[row])
                        .await?;
                }
            } else {
                tracing::trace!(job = %job.id, path = original, "reused archive candidate audio");
            }
            (Some(features.0), evidence)
        }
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

pub(super) async fn inspect_selections(
    group: &Group,
    paths: &[String],
    app: &Application,
    job: &Job,
    options: &MusicArchiveOptions,
    versions: &BTreeMap<String, Option<String>>,
    mut rows: BTreeMap<String, Decision>,
) -> Result<BTreeMap<String, Decision>> {
    let synchronized = album_metadata(group, paths, app, job, options, &mut rows).await?;
    for members in group.buckets.values().filter(|members| members.len() > 1) {
        queue::check_cancelled()?;
        let branch = group.inputs[&members[0]]
            .branch
            .expect("routed archive bucket");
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
        let ready = members
            .iter()
            .filter(|path| !rows.contains_key(*path))
            .cloned()
            .collect::<Vec<_>>();
        let reads = stream::iter(ready)
            .map(|path| async move {
                let input = group.inputs[&path].clone();
                let version = versions.get(&path).and_then(Option::as_deref);
                let evidence =
                    inspect(app, &path, input.clone(), job, output, strategy, version).await?;
                anyhow::Ok((path, input, evidence))
            })
            .buffered(queue::ACTIVE_FILES);
        tokio::pin!(reads);
        let mut available = Vec::new();
        let mut unavailable = members
            .iter()
            .filter(|path| rows.contains_key(*path))
            .map(|path| (path.clone(), group.inputs[path].clone(), None))
            .collect::<Vec<_>>();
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
                    std::path::Path::new(&observed[index].1.member.path).starts_with(destination)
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
            let decision =
                archive_selection::select(&candidates, mode).expect("nonempty archive candidates");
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
                    lookup_failures: synchronized
                        .get(name)
                        .map(|album| album.lookup_failures.clone())
                        .unwrap_or_default(),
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
                represented.extend(group.report.candidates.iter().map(|peer| peer.path.clone()));
            }
        }
        let output = options.albums.as_ref().expect("album rule").output;
        for (name, metadata) in synchronized {
            if represented.contains(&name) {
                continue;
            }
            let Some(input) = group.inputs.get(&name) else {
                continue;
            };
            let plan = content::Plan::prepare(output, &input.member, None, Some(&metadata))?;
            if plan.is_none() && metadata.lookup_failures.is_empty() {
                continue;
            }
            let cohort = Cohort {
                report: ArchiveSelectionReport {
                    winner: name.clone(),
                    quality: None,
                    candidates: vec![],
                    fingerprint_unavailable: false,
                    contributions: plan
                        .as_ref()
                        .map(|plan| plan.contributions().clone())
                        .unwrap_or_default(),
                    rejected: vec![],
                    unapplied: vec![],
                },
                stamps: BTreeMap::from([(name.clone(), Stamp::new(input))]),
                content: plan,
                lookup_failures: metadata.lookup_failures.clone(),
            };
            rows.insert(name, Decision::Selection(Box::new(cohort)));
        }
    }
    Ok(rows)
}

async fn album_metadata(
    group: &Group,
    paths: &[String],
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
    let mut synchronized = BTreeMap::new();
    let destination = rule.destination.as_deref().unwrap_or_default();
    for edition in group.editions.values() {
        queue::check_cancelled()?;
        let blocked = edition
            .members
            .iter()
            .filter(|(name, _)| rows.contains_key(name))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        if !blocked.is_empty() {
            for (name, _) in &edition.members {
                rows.entry(name.clone())
                    .or_insert_with(|| Decision::Withheld(Issue::blocked(blocked.clone())));
            }
            continue;
        }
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
                let root = if let Some(path) = &path {
                    edition
                        .members
                        .iter()
                        .find(|(_, input)| input.member.path == *path)
                        .map_or(path.as_str(), |(name, _)| name)
                } else {
                    let Some((name, _)) = edition
                        .members
                        .iter()
                        .find(|(name, _)| paths.binary_search(name).is_ok())
                    else {
                        continue;
                    };
                    name
                };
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
