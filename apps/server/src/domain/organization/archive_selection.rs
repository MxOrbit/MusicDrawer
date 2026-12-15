//! Select within a caller-scoped archive slot using observed evidence.

use std::collections::HashMap;

use uuid::Uuid;

use crate::domain::{
    duplicates::{
        DuplicateEvidence,
        matching::{ArchiveIdentity, ArchiveMismatch, Candidate, archive_evidence},
    },
    lyrics::{self, LyricAnalysis, LyricGroup, LyricReason, LyricSide, LyricState, LyricTrack},
    quality::{AttachmentQuality, AttachmentQualityReason, AudioQualityReason, date_precision},
    refinement::{EditField, EditableTags},
};

use super::{normalized_date, release::mbid};

pub struct ArchiveCandidate<'a> {
    pub audio: &'a Candidate,
    pub identity: ArchiveIdentity<'a>,
    /// Fields observed in the candidate's tags.
    pub tags: Option<&'a EditableTags>,
    /// A recording identifier independently verified for this candidate.
    pub verified_recording_id: Option<Uuid>,
    pub embedded_cover: Option<AttachmentQuality>,
    pub lyrics: &'a [ArchiveLyric<'a>],
    /// Verified track-owned, non-lyric attachments. Album attachments are independent.
    pub sidecars: &'a [ArchiveSidecar<'a>],
}

impl<'a> ArchiveCandidate<'a> {
    pub fn new(audio: &'a Candidate, identity: ArchiveIdentity<'a>) -> Self {
        Self {
            audio,
            identity,
            tags: None,
            verified_recording_id: None,
            embedded_cover: None,
            lyrics: &[],
            sidecars: &[],
        }
    }
}

pub struct ArchiveLyric<'a> {
    pub analysis: &'a LyricAnalysis,
    pub group: Option<&'a LyricGroup>,
}

pub struct ArchiveSidecar<'a> {
    /// Shared name supplied by the caller for attachments with the same role.
    pub name: &'a str,
    pub quality: Option<AttachmentQuality>,
}

pub enum SelectionMode<'a> {
    Best,
    Merge {
        /// Existing target in this bucket, if any. Assets retain the target on ties.
        target: Option<usize>,
        /// Candidate indexes in metadata preference order, followed by the target
        /// and the shared audio quality order. Only admitted candidates contribute.
        metadata_priority: &'a [usize],
    },
}

#[derive(Debug)]
pub struct ArchiveSelection {
    pub winner: usize,
    /// Decisive criterion against the strongest admitted peer.
    pub reason: Option<AudioQualityReason>,
    pub peers: Vec<PeerAssessment>,
    /// Fingerprint limitations in input order, including when exact evidence sufficed.
    pub fingerprint_degradation: Vec<Option<&'static str>>,
    pub merge: Option<MergeContributions>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PeerAssessment {
    pub candidate: usize,
    /// On success, evidence between this peer and the winner.
    pub evidence: Result<DuplicateEvidence, ArchiveRejection>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ArchiveRejection {
    pub against: usize,
    pub reason: ArchiveMismatch,
}

#[derive(Debug, Default)]
pub struct MergeContributions {
    pub fields: Vec<FieldContribution>,
    pub(crate) metadata_order: Vec<usize>,
    pub cover: Option<CoverContribution>,
    pub lyrics: Vec<LyricContribution>,
    pub sidecars: Vec<SidecarContribution>,
    /// Retain these originals even if a usable lyric was selected for the same group.
    pub protected_lyrics: Vec<(AssetSource, LyricReason)>,
    /// Candidates with unresolved lyrics reported at audio inspection.
    pub unknown_lyrics: Vec<usize>,
    /// Attachments with unresolved quality, an unverified name or a CUE role.
    pub protected_sidecars: Vec<AssetSource>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldContribution {
    pub field: EditField,
    pub candidate: usize,
    pub reason: FieldReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldReason {
    MetadataPriority,
    FilledMissing,
    DatePrecision,
    VerifiedIdentifier,
    VerifiedPosition,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoverContribution {
    pub candidate: usize,
    pub reason: Option<AttachmentQualityReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AssetSource {
    pub candidate: usize,
    /// Index into that candidate's lyrics or sidecars, respectively.
    pub item: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LyricContribution {
    pub source: AssetSource,
    pub reason: Option<LyricReason>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SidecarContribution {
    pub source: AssetSource,
    pub reason: Option<AttachmentQualityReason>,
}

/// The caller supplies distinct candidates from one authorized container and
/// slot or unalbum bucket. A rejected peer stays eligible for separate placement.
pub fn select(
    candidates: &[ArchiveCandidate<'_>],
    mode: SelectionMode<'_>,
) -> Option<ArchiveSelection> {
    let compare = |left: usize, right: usize| {
        candidates[left]
            .audio
            .quality()
            .compare(&candidates[right].audio.quality())
    };
    let mut ranked = (0..candidates.len()).collect::<Vec<_>>();
    ranked.sort_unstable_by(|&left, &right| compare(right, left).0.then_with(|| left.cmp(&right)));
    let (&winner, others) = ranked.split_first()?;
    let mut admitted = vec![winner];
    let mut peers = Vec::with_capacity(others.len());
    for &candidate in others {
        let check = |against: usize| {
            let first = &candidates[against];
            let second = &candidates[candidate];
            archive_evidence(first.audio, first.identity, second.audio, second.identity)
                .map_err(|reason| ArchiveRejection { against, reason })
        };
        let evidence = check(winner).and_then(|evidence| {
            // A partially identified release or a similar fingerprint can
            // match two candidates that contradict each other.
            for &peer in &admitted[1..] {
                check(peer)?;
            }
            Ok(evidence)
        });
        if evidence.is_ok() {
            admitted.push(candidate);
        }
        peers.push(PeerAssessment {
            candidate,
            evidence,
        });
    }
    let reason = admitted.get(1).map(|&peer| compare(winner, peer).1);
    let merge = match mode {
        SelectionMode::Best => None,
        SelectionMode::Merge {
            target,
            metadata_priority,
        } if reason.is_some() => Some(contributions(
            candidates,
            &admitted,
            target,
            metadata_priority,
        )),
        SelectionMode::Merge { .. } => None,
    };
    Some(ArchiveSelection {
        winner,
        reason,
        peers,
        fingerprint_degradation: candidates
            .iter()
            .map(|candidate| candidate.audio.weak_diagnostic())
            .collect(),
        merge,
    })
}

fn contributions(
    candidates: &[ArchiveCandidate<'_>],
    admitted: &[usize],
    target: Option<usize>,
    metadata_priority: &[usize],
) -> MergeContributions {
    let audio = candidates[admitted[0]].audio;
    let track = LyricTrack {
        title: audio.file.media.title.as_deref(),
        duration_ms: audio.file.duration_ms,
    };
    let mut assets = admitted.to_vec();
    assets.sort_by_key(|&index| target != Some(index));
    let mut metadata = assets.clone();
    metadata.sort_by_key(|index| {
        metadata_priority
            .iter()
            .position(|preferred| preferred == index)
            .unwrap_or(usize::MAX)
    });

    let mut merge = MergeContributions {
        fields: select_fields(candidates, &metadata),
        metadata_order: metadata,
        cover: select_cover(candidates, &assets),
        unknown_lyrics: admitted
            .iter()
            .copied()
            .filter(|&index| candidates[index].audio.file.media.lyrics_unknown)
            .collect(),
        ..MergeContributions::default()
    };
    select_lyrics(candidates, &assets, track, &mut merge);
    select_sidecars(candidates, &assets, &mut merge);
    merge
}

fn select_fields(
    candidates: &[ArchiveCandidate<'_>],
    metadata: &[usize],
) -> Vec<FieldContribution> {
    use EditField::*;

    EditField::ALL
        .into_iter()
        .filter_map(|field| {
            let eligible = || {
                metadata
                    .iter()
                    .copied()
                    .filter(|&index| has_tag(&candidates[index], field))
            };
            let first = eligible().next()?;
            let mut candidate = first;
            let mut reason = match field {
                RecordingId | ReleaseId => FieldReason::VerifiedIdentifier,
                Track | Disc => FieldReason::VerifiedPosition,
                _ if first == metadata[0] => FieldReason::MetadataPriority,
                _ => FieldReason::FilledMissing,
            };
            if field == Date {
                let dates = eligible().filter_map(|index| {
                    let date = candidates[index]
                        .tags?
                        .date
                        .as_deref()
                        .and_then(normalized_date)?;
                    Some((index, date))
                });
                let best = preferred_date(dates)?;
                if best != first {
                    candidate = best;
                    reason = FieldReason::DatePrecision;
                }
            }
            // Equally trusted but conflicting recording IDs cannot be inferred from quality.
            if field == RecordingId
                && eligible().any(|index| {
                    candidates[index].verified_recording_id
                        != candidates[first].verified_recording_id
                })
            {
                return None;
            }
            Some(FieldContribution {
                field,
                candidate,
                reason,
            })
        })
        .collect()
}

fn has_tag(candidate: &ArchiveCandidate<'_>, field: EditField) -> bool {
    let Some(tags) = candidate.tags else {
        return false;
    };
    let present = |value: &Option<String>| {
        value
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty() && !text.contains('\0'))
    };
    let valid_id = |value: &Option<String>, verified| {
        value
            .as_deref()
            .and_then(mbid)
            .is_some_and(|id| Some(id) == verified)
    };
    use EditField::*;
    match (field, candidate.identity) {
        (Title, _) => present(&tags.title),
        (Artist, _) => present(&tags.artist),
        (Date, _) => tags.date.as_deref().and_then(normalized_date).is_some(),
        (RecordingId, _) => valid_id(&tags.recording_id, candidate.verified_recording_id),
        (Album, ArchiveIdentity::VerifiedRelease { .. }) => present(&tags.album),
        (AlbumArtist, ArchiveIdentity::VerifiedRelease { .. }) => present(&tags.album_artist),
        (ReleaseId, ArchiveIdentity::VerifiedRelease { release, .. }) => {
            valid_id(&tags.release_id, release.mbid())
        }
        (Track, ArchiveIdentity::VerifiedRelease { track, .. }) => {
            track.is_some_and(|verified| tags.track == Some(verified))
        }
        (Disc, ArchiveIdentity::VerifiedRelease { disc, .. }) => {
            disc.is_some_and(|verified| tags.disc == Some(verified))
        }
        _ => false,
    }
}

fn preferred_date(dates: impl IntoIterator<Item = (usize, String)>) -> Option<usize> {
    let mut dates = dates.into_iter();
    let (first, base) = dates.next()?;
    let mut best = first;
    let mut most_precise = base.clone();
    for (index, date) in dates {
        if date_precision(&date, &base).is_none() {
            continue;
        }
        match date_precision(&date, &most_precise) {
            None => return Some(first),
            Some(order) if order.is_gt() => {
                best = index;
                most_precise = date;
            }
            Some(_) => {}
        }
    }
    Some(best)
}

fn select_cover(candidates: &[ArchiveCandidate<'_>], order: &[usize]) -> Option<CoverContribution> {
    let (choice, quality) = order
        .iter()
        .copied()
        .filter_map(|candidate| {
            let quality = candidates[candidate].embedded_cover?;
            matches!(quality, AttachmentQuality::Image { .. }).then_some((candidate, quality))
        })
        .fold(
            None,
            |current: Option<(CoverContribution, AttachmentQuality)>, (candidate, quality)| {
                let reason = if let Some((mut previous, old)) = current {
                    match quality.compare(old) {
                        Some((order, reason)) if order.is_gt() => Some(reason),
                        Some((_, reason)) => {
                            previous.reason.get_or_insert(reason);
                            return Some((previous, old));
                        }
                        None => return current,
                    }
                } else {
                    None
                };
                Some((CoverContribution { candidate, reason }, quality))
            },
        )?;
    quality.compare(quality).map(|_| choice)
}

fn select_lyrics(
    candidates: &[ArchiveCandidate<'_>],
    order: &[usize],
    track: LyricTrack<'_>,
    merge: &mut MergeContributions,
) {
    let mut groups = HashMap::<&LyricGroup, usize>::new();
    let mut choices = Vec::<LyricContribution>::new();
    let observed = |source: AssetSource| &candidates[source.candidate].lyrics[source.item];
    for &candidate in order {
        for (item, lyric) in candidates[candidate].lyrics.iter().enumerate() {
            let source = AssetSource { candidate, item };
            let Some(group) = lyric.group else {
                merge
                    .protected_lyrics
                    .push((source, LyricReason::UncertainGroup));
                continue;
            };
            let Some(&slot) = groups.get(group) else {
                groups.insert(group, choices.len());
                choices.push(LyricContribution {
                    source,
                    reason: None,
                });
                continue;
            };
            let choice = &mut choices[slot];
            let old = observed(choice.source);
            let compare = lyrics::compare(
                (lyric.analysis, lyric.group),
                (old.analysis, old.group),
                track,
            );
            if compare.preserve_both {
                let protected = if compare.preferred == Some(LyricSide::Source) {
                    choice.source
                } else {
                    source
                };
                if observed(protected).analysis.state != LyricState::Empty {
                    merge.protected_lyrics.push((protected, compare.reason));
                }
            }
            if compare.preferred == Some(LyricSide::Source) {
                *choice = LyricContribution {
                    source,
                    reason: Some(compare.reason),
                };
            } else {
                choice.reason.get_or_insert(compare.reason);
            }
        }
    }
    for choice in choices {
        let lyric = observed(choice.source);
        if lyric.analysis.suitable_for(track) {
            merge.lyrics.push(choice);
        } else if lyric.analysis.state != LyricState::Empty {
            let sample = (lyric.analysis, lyric.group);
            let reason = lyrics::compare(sample, sample, track).reason;
            merge.protected_lyrics.push((choice.source, reason));
        }
    }
}

fn select_sidecars(
    candidates: &[ArchiveCandidate<'_>],
    order: &[usize],
    merge: &mut MergeContributions,
) {
    let mut names = HashMap::<&str, (usize, AttachmentQuality)>::new();
    for &candidate in order {
        for (item, sidecar) in candidates[candidate].sidecars.iter().enumerate() {
            let source = AssetSource { candidate, item };
            let cue = sidecar
                .name
                .rsplit('.')
                .next()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("cue"));
            let Some(quality) = sidecar
                .quality
                .filter(|_| !cue && !sidecar.name.trim().is_empty())
            else {
                merge.protected_sidecars.push(source);
                continue;
            };
            if let Some((slot, old)) = names.get_mut(sidecar.name) {
                let Some((order, reason)) = quality.compare(*old) else {
                    merge.protected_sidecars.push(source);
                    continue;
                };
                let choice = &mut merge.sidecars[*slot];
                if order.is_gt() {
                    *choice = SidecarContribution {
                        source,
                        reason: Some(reason),
                    };
                    *old = quality;
                } else {
                    choice.reason.get_or_insert(reason);
                }
            } else if quality.compare(quality).is_some() {
                names.insert(sidecar.name, (merge.sidecars.len(), quality));
                merge.sidecars.push(SidecarContribution {
                    source,
                    reason: None,
                });
            } else {
                merge.protected_sidecars.push(source);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        duplicates::{DuplicateFile, matching::groups},
        lyrics::LyricCarrier,
        media::Media,
        music_unit::{MusicUnit, UnitComparison},
        organization::{AlbumTags, release_identities},
    };

    fn candidate(path: &str) -> Candidate {
        Candidate {
            file: DuplicateFile {
                path: path.into(),
                file_id: None,
                media: Media {
                    title: Some("Song".into()),
                    artist: Some("Artist".into()),
                    ..Default::default()
                },
                scan_lyrics_bytes: Some(0),
                codec: None,
                lossless: Some(true),
                duration_ms: Some(40_000),
                bitrate_kbps: None,
                sample_rate: Some(44_100),
                bit_depth: Some(16),
                channels: Some(2),
                size: 1_024,
                modified_ms: 10,
            },
            bytes: blake3::hash(path.as_bytes()).to_hex().to_string(),
            pcm: Some("same audio".into()),
            fingerprint: None,
            modified_nanos: 10_000_000,
        }
    }

    #[test]
    fn archive_and_duplicates_agree_on_quality_and_stable_ties() {
        let mut audio = [candidate("z.wav"), candidate("a.flac")];
        let decision = |audio: &[Candidate], mode| {
            let candidates = audio
                .iter()
                .map(|audio| ArchiveCandidate::new(audio, ArchiveIdentity::Single))
                .collect::<Vec<_>>();
            select(&candidates, mode).unwrap()
        };

        for (reason, path) in [
            (AudioQualityReason::StableOrder, "a.flac"),
            (AudioQualityReason::BitDepth, "z.wav"),
        ] {
            let results = groups(&audio);
            let best = decision(&audio, SelectionMode::Best);
            let merge = decision(
                &audio,
                SelectionMode::Merge {
                    target: Some(0),
                    metadata_priority: &[],
                },
            );
            assert_eq!(results[0].recommended, path);
            assert_eq!(results[0].recommendation_reason, Some(reason));
            assert_eq!(audio[best.winner].file.path, path);
            assert_eq!(best.reason, Some(reason));
            assert_eq!(best.peers[0].evidence, Ok(DuplicateEvidence::IdenticalPcm));
            assert_eq!(
                best.fingerprint_degradation,
                [Some("fingerprint unavailable"); 2]
            );
            assert!(best.merge.is_none());
            assert_eq!(merge.winner, best.winner);
            assert_eq!(merge.reason, best.reason);
            assert!(merge.merge.is_some());
            audio[0].file.bit_depth = Some(24);
        }
        let unit =
            |copy: &Candidate| MusicUnit::from_evidence(&copy.file.path, &copy.bytes, Some([]));
        assert_eq!(
            unit(&audio[0]).compare(&unit(&audio[1])),
            UnitComparison::DifferentFile
        );
    }

    #[test]
    fn metadata_preference_and_date_precision_are_independent() {
        let release_id = "ce8bc458-d683-4ae3-a1f1-e0a17b0f07d8";
        let recording_id = "1f2a8d0f-2124-4c24-b8d0-c7f59e4510b1";
        let release = release_identities(&AlbumTags {
            albums: vec!["Record".into()],
            release_ids: vec![release_id.into()],
            ..Default::default()
        })
        .remove(0);
        let identity = ArchiveIdentity::VerifiedRelease {
            release: &release,
            disc: Some(1),
            track: Some(1),
        };
        let audio = [candidate("a.flac"), candidate("z.wav"), candidate("c.wav")];
        let source = EditableTags {
            artist: Some("Source spelling".into()),
            date: Some("2024-10-12".into()),
            release_id: Some(release_id.into()),
            recording_id: Some(release_id.into()),
            track: Some(1),
            ..Default::default()
        };
        let target = EditableTags {
            artist: Some("Target spelling".into()),
            date: Some("2024".into()),
            recording_id: Some(recording_id.into()),
            track: Some(99),
            ..Default::default()
        };
        let conflicting = EditableTags {
            date: Some("2024-09-10".into()),
            ..Default::default()
        };
        let mut inputs = audio
            .each_ref()
            .map(|audio| ArchiveCandidate::new(audio, identity));
        inputs[0].tags = Some(&source);
        inputs[1].tags = Some(&target);
        inputs[1].verified_recording_id = Uuid::parse_str(recording_id).ok();
        inputs[2].tags = Some(&conflicting);
        let merge = |inputs, metadata_priority| {
            select(
                inputs,
                SelectionMode::Merge {
                    target: Some(1),
                    metadata_priority,
                },
            )
            .unwrap()
            .merge
            .unwrap()
        };
        let field = |merge: &MergeContributions, field| {
            let choice = merge
                .fields
                .iter()
                .find(|choice| choice.field == field)
                .unwrap();
            (choice.candidate, choice.reason)
        };
        let preferred = merge(&inputs[..2], &[]);
        use EditField::*;
        use FieldReason::*;
        assert_eq!(field(&preferred, Artist), (1, MetadataPriority));
        assert_eq!(field(&preferred, Date), (0, DatePrecision));
        assert_eq!(field(&preferred, RecordingId), (1, VerifiedIdentifier));
        assert_eq!(field(&preferred, ReleaseId), (0, VerifiedIdentifier));
        assert_eq!(field(&preferred, Track), (0, VerifiedPosition));
        assert_eq!(field(&merge(&inputs, &[]), Date), (1, MetadataPriority));
        let source_first = merge(&inputs, &[0]);
        assert_eq!(field(&source_first, Artist), (0, MetadataPriority));
        assert_eq!(field(&source_first, Date), (0, MetadataPriority));
    }

    #[test]
    fn asset_choices_use_shared_comparators_and_protect_uncertain_content() {
        let audio = [candidate("a.flac"), candidate("z.wav")];
        let mut inputs = audio
            .each_ref()
            .map(|audio| ArchiveCandidate::new(audio, ArchiveIdentity::Single));
        let line = lyrics::analyze("[00:04.00]A line of lyrics", "lrc");
        let plain = lyrics::analyze("A line of lyrics", "lrc");
        let wrong = lyrics::analyze("[ti:Another song]\n[00:01.00]Wrong track", "lrc");
        let unknown = lyrics::analyze("[00:00.bad]", "lrc");
        let en = plain.group(LyricCarrier::Sidecar, Some("en"), None);
        let zh = line.group(LyricCarrier::Sidecar, Some("zh"), None);
        let embedded = plain.group(LyricCarrier::Embedded, Some("en"), None);
        let lyrics = [
            [
                ArchiveLyric {
                    analysis: &line,
                    group: en.as_ref(),
                },
                ArchiveLyric {
                    analysis: &plain,
                    group: embedded.as_ref(),
                },
                ArchiveLyric {
                    analysis: &line,
                    group: zh.as_ref(),
                },
            ],
            [
                ArchiveLyric {
                    analysis: &plain,
                    group: en.as_ref(),
                },
                ArchiveLyric {
                    analysis: &wrong,
                    group: en.as_ref(),
                },
                ArchiveLyric {
                    analysis: &unknown,
                    group: zh.as_ref(),
                },
            ],
        ];
        let sidecars = [
            [
                ArchiveSidecar {
                    name: ".txt",
                    quality: Some(AttachmentQuality::Document { bytes: 5 }),
                },
                ArchiveSidecar {
                    name: ".cue",
                    quality: Some(AttachmentQuality::Document { bytes: 90 }),
                },
            ],
            [
                ArchiveSidecar {
                    name: ".txt",
                    quality: Some(AttachmentQuality::Document { bytes: 25 }),
                },
                ArchiveSidecar {
                    name: ".nfo",
                    quality: None,
                },
            ],
        ];
        for (index, input) in inputs.iter_mut().enumerate() {
            input.lyrics = &lyrics[index];
            input.sidecars = &sidecars[index];
            input.embedded_cover = Some(AttachmentQuality::Image {
                pixels: Some(100),
                bytes: 50,
            });
        }
        let merge = select(
            &inputs,
            SelectionMode::Merge {
                target: Some(1),
                metadata_priority: &[],
            },
        )
        .unwrap()
        .merge
        .unwrap();
        assert_eq!(
            merge.cover,
            Some(CoverContribution {
                candidate: 1,
                reason: Some(AttachmentQualityReason::Equal)
            })
        );
        assert_eq!(
            merge
                .lyrics
                .iter()
                .map(|choice| choice.source)
                .collect::<Vec<_>>(),
            [
                AssetSource {
                    candidate: 0,
                    item: 0
                },
                AssetSource {
                    candidate: 0,
                    item: 2
                },
                AssetSource {
                    candidate: 0,
                    item: 1
                },
            ]
        );
        assert_eq!(merge.lyrics[0].reason, Some(LyricReason::TimingPrecision));
        assert_eq!(merge.lyrics[1].reason, Some(LyricReason::UnknownContent));
        assert_eq!(
            merge.protected_lyrics,
            [
                (
                    AssetSource {
                        candidate: 1,
                        item: 1
                    },
                    LyricReason::TrackTitle
                ),
                (
                    AssetSource {
                        candidate: 1,
                        item: 2
                    },
                    LyricReason::UnknownContent
                ),
            ]
        );
        assert_eq!(
            merge.sidecars,
            [SidecarContribution {
                source: AssetSource {
                    candidate: 1,
                    item: 0
                },
                reason: Some(AttachmentQualityReason::Size),
            }]
        );
        assert_eq!(
            merge.protected_sidecars,
            [
                AssetSource {
                    candidate: 1,
                    item: 1
                },
                AssetSource {
                    candidate: 0,
                    item: 1
                },
            ]
        );
    }
}
