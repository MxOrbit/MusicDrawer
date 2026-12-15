use std::collections::{HashMap, HashSet};

use super::{DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicatePair, DuplicateState};
use crate::domain::media::Media;
use crate::domain::organization::{ReleaseIdentity, normalize, normalized_artist};
use crate::domain::quality::{AudioQuality, AudioQualityReason};

pub struct Candidate {
    pub file: DuplicateFile,
    /// Digest of all file bytes.
    pub bytes: String,
    /// Digest of verified full-resolution PCM, including its format and frame count.
    pub pcm: Option<String>,
    /// Full-track Chromaprint words from the same algorithm configuration.
    pub fingerprint: Option<Vec<u32>>,
    pub modified_nanos: i128,
}

impl Candidate {
    pub fn quality(&self) -> AudioQuality<'_> {
        AudioQuality {
            decodable: self.pcm.as_ref().is_some_and(|digest| !digest.is_empty())
                || self
                    .fingerprint
                    .as_ref()
                    .is_some_and(|words| !words.is_empty()),
            lossless: self.file.lossless,
            bit_depth: self.file.bit_depth,
            sample_rate: self.file.sample_rate,
            bitrate_kbps: self.file.bitrate_kbps,
            modified_nanos: self.modified_nanos,
            valid_lyrics: self
                .file
                .scan_lyrics_bytes
                .or(self.file.media.lyrics_bytes)
                .is_some_and(|bytes| bytes > 0),
            path: &self.file.path,
        }
    }

    pub(crate) fn weak_diagnostic(&self) -> Option<&'static str> {
        Fingerprint::from_candidate(self).err()
    }
}

type Edge = (usize, usize, DuplicateEvidence);

/// Candidates are ordered by discovery. Each group and pair preserves that order.
pub fn groups(candidates: &[Candidate]) -> Vec<DuplicateGroup> {
    let mut edges = exact_pairs(candidates);
    let mut connected = Components::new(candidates.len());
    for &(left, right, _) in &edges {
        connected.join(left, right);
    }

    for (left, right) in weak_pairs(candidates) {
        connected.join(left, right);
        edges.push((left, right, DuplicateEvidence::SimilarAudio));
    }
    edges.sort_unstable_by_key(|&(left, right, _)| (left, right));

    let mut members = vec![Vec::new(); candidates.len()];
    for (index, _) in candidates.iter().enumerate() {
        members[connected.root(index)].push(index);
    }
    let mut pairs = vec![Vec::new(); candidates.len()];
    for edge in edges {
        pairs[connected.root(edge.0)].push(edge);
    }

    let mut result = members
        .into_iter()
        .zip(pairs)
        .filter(|(members, _)| members.len() > 1)
        .map(|(members, pairs)| {
            let first = members[0];
            let (keeper, reason) = recommend(candidates, &members, &pairs);
            let group = DuplicateGroup {
                id: first.to_string(),
                files: members
                    .into_iter()
                    .map(|index| candidates[index].file.clone())
                    .collect(),
                pairs: pairs
                    .into_iter()
                    .map(|(left, right, evidence)| DuplicatePair {
                        left: candidates[left].file.path.clone(),
                        right: candidates[right].file.path.clone(),
                        evidence,
                    })
                    .collect(),
                recommended: candidates[keeper].file.path.clone(),
                recommendation_reason: Some(reason),
                state: DuplicateState::Open,
                deletion_timed_out: false,
                deleted: Vec::new(),
                diagnostic: None,
            };
            (first, group)
        })
        .collect::<Vec<_>>();
    result.sort_unstable_by_key(|(first, _)| *first);
    result.into_iter().map(|(_, group)| group).collect()
}

fn exact_pairs(candidates: &[Candidate]) -> Vec<Edge> {
    let mut bytes: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut pcm: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut edges = Vec::new();
    for (right, candidate) in candidates.iter().enumerate() {
        if !candidate.bytes.is_empty() {
            let previous = bytes.entry(&candidate.bytes).or_default();
            edges.extend(
                previous
                    .iter()
                    .map(|&left| (left, right, DuplicateEvidence::IdenticalFile)),
            );
            previous.push(right);
        }
        if let Some(digest) = candidate.pcm.as_deref().filter(|digest| !digest.is_empty()) {
            let previous = pcm.entry(digest).or_default();
            edges.extend(
                previous
                    .iter()
                    .copied()
                    .filter(|&left| !identical_bytes(&candidates[left], candidate))
                    .map(|left| (left, right, DuplicateEvidence::IdenticalPcm)),
            );
            previous.push(right);
        }
    }
    edges
}

fn identical_bytes(left: &Candidate, right: &Candidate) -> bool {
    !left.bytes.is_empty() && left.bytes == right.bytes
}

fn identical_pcm(left: &Candidate, right: &Candidate) -> bool {
    left.pcm
        .as_deref()
        .is_some_and(|pcm| !pcm.is_empty() && Some(pcm) == right.pcm.as_deref())
}

#[derive(Clone, Copy, Debug)]
pub enum ArchiveIdentity<'a> {
    Unverified,
    /// The caller established that this track has no album assignment.
    Single,
    VerifiedRelease {
        release: &'a ReleaseIdentity,
        /// Use disc one when the release was independently verified as single-disc.
        disc: Option<u32>,
        track: Option<u32>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArchiveMismatch {
    UnverifiedRelease,
    UnverifiedAudio,
    DifferentRelease,
    TrackIdentity,
    FingerprintUnavailable,
    DifferentAudio,
}

pub fn direct_evidence(
    left: &Candidate,
    right: &Candidate,
) -> Result<DuplicateEvidence, ArchiveMismatch> {
    if identical_bytes(left, right) {
        return Ok(DuplicateEvidence::IdenticalFile);
    }
    if identical_pcm(left, right) {
        return Ok(DuplicateEvidence::IdenticalPcm);
    }
    let left =
        Fingerprint::from_candidate(left).map_err(|_| ArchiveMismatch::FingerprintUnavailable)?;
    let right =
        Fingerprint::from_candidate(right).map_err(|_| ArchiveMismatch::FingerprintUnavailable)?;
    let limit = MAX_WORD_OFFSET as isize;
    if (-limit..=limit).any(|offset| similar(&left, &right, offset)) {
        Ok(DuplicateEvidence::SimilarAudio)
    } else {
        Err(ArchiveMismatch::DifferentAudio)
    }
}

pub fn archive_evidence(
    left: &Candidate,
    left_identity: ArchiveIdentity<'_>,
    right: &Candidate,
    right_identity: ArchiveIdentity<'_>,
) -> Result<DuplicateEvidence, ArchiveMismatch> {
    use ArchiveIdentity::*;
    use ArchiveMismatch::*;

    match (left_identity, right_identity) {
        (Unverified, _) | (_, Unverified) => return Err(UnverifiedRelease),
        (Single, Single) => {
            if [left, right]
                .iter()
                .any(|audio| has_album(&audio.file.media))
            {
                return Err(UnverifiedRelease);
            }
        }
        (
            VerifiedRelease {
                release: first,
                disc: first_disc,
                track: first_track,
            },
            VerifiedRelease {
                release: second,
                disc: second_disc,
                track: second_track,
            },
        ) => {
            if !first.usable() || !second.usable() {
                return Err(UnverifiedRelease);
            }
            if !first.same_release(second) {
                return Err(DifferentRelease);
            }
            let position = |disc: Option<u32>, track: Option<u32>| {
                disc.filter(|&disc| disc > 0)
                    .zip(track.filter(|&track| track > 0))
            };
            let first = position(first_disc, first_track);
            if first.is_none() || first != position(second_disc, second_track) {
                return Err(TrackIdentity);
            }
        }
        _ => return Err(DifferentRelease),
    }
    let evidence = direct_evidence(left, right)?;
    // Byte equality also holds for two empty or corrupt files. It is useful
    // for a manual comparison, but cannot authorize an archive choice.
    if [left, right]
        .iter()
        .any(|candidate| candidate.file.size == 0 || !candidate.quality().decodable)
    {
        return Err(UnverifiedAudio);
    }
    let single = matches!(left_identity, Single);
    if (single || evidence == DuplicateEvidence::SimilarAudio) && !same_track_tags(left, right) {
        return Err(TrackIdentity);
    }
    if single
        && !track_duration(left)
            .zip(track_duration(right))
            .is_some_and(|(left, right)| compatible_duration(left, right))
    {
        return Err(TrackIdentity);
    }
    Ok(evidence)
}

fn has_album(media: &Media) -> bool {
    media
        .album
        .as_deref()
        .into_iter()
        .chain(
            media
                .cache
                .iter()
                .flat_map(|cache| cache.albums.albums.iter().map(String::as_str)),
        )
        .any(|title| !title.trim().is_empty())
}

fn same_track_tags(left: &Candidate, right: &Candidate) -> bool {
    let same_text = |first: Option<&str>, second: Option<&str>, canonical: fn(&str) -> String| {
        first.zip(second).is_some_and(|(first, second)| {
            let first = canonical(first);
            !first.is_empty() && first == canonical(second)
        })
    };
    let first = &left.file.media;
    let second = &right.file.media;
    same_text(first.title.as_deref(), second.title.as_deref(), normalize)
        && same_text(
            first.artist.as_deref(),
            second.artist.as_deref(),
            normalized_artist,
        )
}

fn track_duration(candidate: &Candidate) -> Option<u64> {
    candidate.file.duration_ms.filter(|&duration| duration > 0)
}

struct Components {
    parent: Vec<usize>,
    size: Vec<usize>,
}

impl Components {
    fn new(count: usize) -> Self {
        Self {
            parent: (0..count).collect(),
            size: vec![1; count],
        }
    }

    fn root(&mut self, mut index: usize) -> usize {
        while self.parent[index] != index {
            self.parent[index] = self.parent[self.parent[index]];
            index = self.parent[index];
        }
        index
    }

    fn join(&mut self, left: usize, right: usize) {
        let mut left = self.root(left);
        let mut right = self.root(right);
        if left == right {
            return;
        }
        if self.size[left] < self.size[right] {
            std::mem::swap(&mut left, &mut right);
        }
        self.parent[right] = left;
        self.size[left] += self.size[right];
    }
}

fn recommend(
    candidates: &[Candidate],
    members: &[usize],
    pairs: &[Edge],
) -> (usize, AudioQualityReason) {
    let compare = |&left: &usize, &right: &usize| {
        candidates[left]
            .quality()
            .compare(&candidates[right].quality())
            .0
    };
    let keeper = members
        .iter()
        .copied()
        .max_by(compare)
        .expect("duplicate group has members");
    let peer = pairs
        .iter()
        .filter_map(|&(left, right, _)| {
            if left == keeper {
                Some(right)
            } else if right == keeper {
                Some(left)
            } else {
                None
            }
        })
        .max_by(compare)
        .expect("duplicate group member has a direct match");
    let (_, reason) = candidates[keeper]
        .quality()
        .compare(&candidates[peer].quality());
    (keeper, reason)
}

// Chromaprint's default configuration yields roughly eight 32-bit words per second.
const MAX_WORD_OFFSET: usize = 16;
const MIN_OVERLAP: usize = 64;
const MAX_DURATION_DELTA_MS: u64 = 2_000;
const REGIONS: usize = 5;
const ANCHOR_SPAN: usize = 8;
const MAX_POSTINGS: usize = 64;
const LOCAL_WINDOW_WORDS: usize = 24;
const LOCAL_ERROR_PERCENT: usize = 24;
const SECTION_ERROR_PERCENT: usize = 18;
const TOTAL_ERROR_PERCENT: usize = 12;

struct Fingerprint<'a> {
    duration: u64,
    words: &'a [u32],
}

impl<'a> Fingerprint<'a> {
    fn from_candidate(candidate: &'a Candidate) -> Result<Self, &'static str> {
        let duration =
            track_duration(candidate).ok_or("track duration unavailable for weak matching")?;
        let words = candidate
            .fingerprint
            .as_deref()
            .ok_or("fingerprint unavailable")?;
        if words.len() < MIN_OVERLAP {
            return Err("fingerprint is too short for weak matching");
        }
        if !informative(words) {
            return Err("fingerprint does not vary enough for weak matching");
        }
        Ok(Self { duration, words })
    }

    fn anchor_position(&self, region: usize) -> usize {
        (self.words.len() - ANCHOR_SPAN - 1) * (region + 1) / (REGIONS + 1)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct AnchorKey {
    duration_bucket: u64,
    region: usize,
    band: usize,
    value: u16,
}

fn anchor_bands(words: &[u32], position: usize) -> impl Iterator<Item = (usize, u16)> {
    let first = words[position];
    let middle = words[position + ANCHOR_SPAN / 2];
    let last = words[position + ANCHOR_SPAN];
    // Each band uses different bits from three separated words so a few codec-induced changes
    // can leave a shared index key. Only full aligned fingerprints are scored for evidence.
    (0..8).map(move |band| {
        let low = (first >> (band * 4)) & 15;
        let mid = (middle >> ((band + 3) % 8 * 4)) & 15;
        let high = (last >> ((band + 5) % 8 * 4)) & 15;
        (band, (low | mid << 4 | high << 8) as u16)
    })
}

fn weak_pairs(candidates: &[Candidate]) -> Vec<(usize, usize)> {
    let fingerprints = candidates
        .iter()
        .map(|candidate| Fingerprint::from_candidate(candidate).ok())
        .collect::<Vec<_>>();
    let mut index: HashMap<AnchorKey, Vec<(usize, usize)>> = HashMap::new();
    for (file, fingerprint) in fingerprints.iter().enumerate() {
        let Some(fingerprint) = fingerprint else {
            continue;
        };
        for region in 0..REGIONS {
            let position = fingerprint.anchor_position(region);
            for (band, value) in anchor_bands(fingerprint.words, position) {
                let entries = index
                    .entry(AnchorKey {
                        duration_bucket: fingerprint.duration / MAX_DURATION_DELTA_MS,
                        region,
                        band,
                        value,
                    })
                    .or_default();
                if entries.len() <= MAX_POSTINGS {
                    entries.push((file, position));
                }
            }
        }
    }

    let mut pairs = Vec::new();
    let mut alignments = HashMap::new();
    let mut matched = HashSet::new();
    for (right, fingerprint) in fingerprints.iter().enumerate() {
        let Some(fingerprint) = fingerprint else {
            continue;
        };
        alignments.clear();
        matched.clear();
        let duration = fingerprint.duration;
        let delta = duration_tolerance(duration);
        let first_bucket = duration.saturating_sub(delta) / MAX_DURATION_DELTA_MS;
        let last_bucket = duration.saturating_add(delta) / MAX_DURATION_DELTA_MS;
        for region in 0..REGIONS {
            let anchor = fingerprint.anchor_position(region);
            // The two fingerprints' lengths can differ by up to MAX_WORD_OFFSET as well.
            let start = anchor.saturating_sub(2 * MAX_WORD_OFFSET);
            let end = (anchor + 2 * MAX_WORD_OFFSET).min(fingerprint.words.len() - ANCHOR_SPAN - 1);
            for position in start..=end {
                for (band, value) in anchor_bands(fingerprint.words, position) {
                    for duration_bucket in first_bucket..=last_bucket {
                        let key = AnchorKey {
                            duration_bucket,
                            region,
                            band,
                            value,
                        };
                        let Some(entries) = index.get(&key) else {
                            continue;
                        };
                        // Common anchors cannot trigger a comparison burst in a large library.
                        if entries.len() > MAX_POSTINGS {
                            continue;
                        }
                        for &(left, left_position) in
                            entries.iter().take_while(|&&(left, _)| left < right)
                        {
                            if position.abs_diff(left_position) <= MAX_WORD_OFFSET {
                                let offset = position as isize - left_position as isize;
                                *alignments.entry((left, offset)).or_insert(0u8) |= 1 << region;
                            }
                        }
                    }
                }
            }
        }

        for (&(left, offset), regions) in &alignments {
            if regions.count_ones() < 2
                || matched.contains(&left)
                || identical_bytes(&candidates[left], &candidates[right])
                || identical_pcm(&candidates[left], &candidates[right])
            {
                continue;
            }
            let left_print = fingerprints[left].as_ref().expect("indexed fingerprint");
            if similar(left_print, fingerprint, offset) {
                pairs.push((left, right));
                matched.insert(left);
            }
        }
    }
    pairs
}

fn duration_tolerance(duration: u64) -> u64 {
    (duration / 50).clamp(750, MAX_DURATION_DELTA_MS)
}

fn compatible_duration(left: u64, right: u64) -> bool {
    left.abs_diff(right) <= duration_tolerance(left.min(right))
}

fn similar(left: &Fingerprint<'_>, right: &Fingerprint<'_>, offset: isize) -> bool {
    let longer = left.words.len().max(right.words.len());
    if !compatible_duration(left.duration, right.duration)
        || left.words.len().abs_diff(right.words.len()) > MAX_WORD_OFFSET
    {
        return false;
    }
    let (left, right) = if offset >= 0 {
        (left.words, &right.words[offset.unsigned_abs()..])
    } else {
        (&left.words[offset.unsigned_abs()..], right.words)
    };
    let overlap = left.len().min(right.len());
    if overlap < MIN_OVERLAP || overlap * 10 < longer * 9 {
        return false;
    }

    // A shared intro (or outro) cannot offset a poor score elsewhere in the track.
    let mut total_errors = 0;
    let mut local_errors = 0;
    let mut window = [0; LOCAL_WINDOW_WORDS];
    for section in 0..4 {
        let range = overlap * section / 4..overlap * (section + 1) / 4;
        let start = range.start;
        let left = &left[range.clone()];
        let right = &right[range];
        if !informative(left) || !informative(right) {
            return false;
        }
        let mut section_errors = 0;
        for (frame, (left, right)) in (start..).zip(left.iter().zip(right)) {
            let errors = (left ^ right).count_ones() as usize;
            section_errors += errors;
            let slot = &mut window[frame % LOCAL_WINDOW_WORDS];
            local_errors += errors;
            local_errors -= std::mem::replace(slot, errors);
            if frame + 1 >= LOCAL_WINDOW_WORDS
                && 100 * local_errors > LOCAL_ERROR_PERCENT * 32 * LOCAL_WINDOW_WORDS
            {
                return false;
            }
        }
        if 100 * section_errors > SECTION_ERROR_PERCENT * 32 * left.len() {
            return false;
        }
        total_errors += section_errors;
    }
    100 * total_errors <= TOTAL_ERROR_PERCENT * 32 * overlap
}

fn informative(words: &[u32]) -> bool {
    // Silence and stationary tones produce constant or nearly constant fingerprints.
    let delayed = &words[4..];
    let varied = words
        .iter()
        .zip(delayed)
        .filter(|&(&old, &new)| (old ^ new).count_ones() >= 2)
        .count();
    varied * 4 >= delayed.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::organization::archive_selection::{
        ArchiveCandidate, ArchiveRejection, SelectionMode, select,
    };
    use crate::domain::organization::{AlbumTags, release_identities};

    fn candidate(path: &str) -> Candidate {
        Candidate {
            file: DuplicateFile {
                scan_lyrics_bytes: None,
                path: path.into(),
                file_id: None,
                media: Media {
                    title: Some("Same title".into()),
                    ..Media::default()
                },
                codec: None,
                lossless: None,
                duration_ms: Some(40_000),
                bitrate_kbps: None,
                sample_rate: None,
                bit_depth: None,
                channels: None,
                size: 4096,
                modified_ms: 42,
            },
            bytes: path.into(),
            pcm: None,
            fingerprint: None,
            modified_nanos: 42_000_001,
        }
    }

    fn words(seed: u32) -> Vec<u32> {
        let mut state = seed;
        (0..300)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state
            })
            .collect()
    }

    fn with_print(path: &str, print: Vec<u32>) -> Candidate {
        Candidate {
            fingerprint: Some(print),
            ..candidate(path)
        }
    }

    fn pairs(group: &DuplicateGroup) -> Vec<(&str, &str, DuplicateEvidence)> {
        group
            .pairs
            .iter()
            .map(|pair| (pair.left.as_str(), pair.right.as_str(), pair.evidence))
            .collect()
    }

    #[test]
    fn exact_priority_direct_pairs_and_scan_order() {
        let orphan = candidate("orphan.flac");
        let mut first = candidate("z.flac");
        let mut second = candidate("y.flac");
        let mut third = candidate("x.wav");
        let mut fourth = candidate("a/track.mp3");
        let mut fifth = candidate("b/track.mp3");
        first.pcm = Some("frames".into());
        second.bytes.clone_from(&first.bytes);
        second.pcm.clone_from(&first.pcm);
        third.pcm.clone_from(&first.pcm);
        fourth.bytes.clone_from(&first.bytes);
        fifth.bytes.clone_from(&fourth.bytes);
        let result = groups(&[orphan, first, second, third, fourth, fifth]);

        assert_eq!(result.len(), 1);
        let group = &result[0];
        assert_eq!(group.id, "1");
        assert_eq!(group.recommended, "x.wav");
        assert_eq!(
            group.recommendation_reason,
            Some(AudioQualityReason::StableOrder)
        );
        assert_eq!(group.state, DuplicateState::Open);
        assert!(group.deleted.is_empty());
        assert_eq!(
            group
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            ["z.flac", "y.flac", "x.wav", "a/track.mp3", "b/track.mp3"]
        );
        use DuplicateEvidence::{IdenticalFile, IdenticalPcm};
        assert_eq!(
            pairs(group),
            [
                ("z.flac", "y.flac", IdenticalFile),
                ("z.flac", "x.wav", IdenticalPcm),
                ("z.flac", "a/track.mp3", IdenticalFile),
                ("z.flac", "b/track.mp3", IdenticalFile),
                ("y.flac", "x.wav", IdenticalPcm),
                ("y.flac", "a/track.mp3", IdenticalFile),
                ("y.flac", "b/track.mp3", IdenticalFile),
                ("a/track.mp3", "b/track.mp3", IdenticalFile),
            ]
        );
    }

    #[test]
    fn empty_digests_and_matching_tags_are_no_evidence() {
        let mut first = candidate("one/song.mp3");
        let mut second = candidate("two/song.mp3");
        first.bytes.clear();
        second.bytes.clear();
        first.pcm = Some(String::new());
        second.pcm = Some(String::new());
        assert!(groups(&[first, second]).is_empty());
    }

    #[test]
    fn recommendation_roundtrips_without_recomputing_historical_evidence() {
        let mut first = candidate("first");
        let mut second = candidate("second");
        second.bytes.clone_from(&first.bytes);
        second.file.codec = Some("flac".into());
        second.file.lossless = Some(true);
        second.file.sample_rate = Some(192_000);
        second.file.bit_depth = Some(32);
        second.file.media.has_cover = true;
        second.file.media.lyrics_bytes = Some(10_000);
        first.pcm = Some("decoded frames".into());
        let mut group = groups(&[first, second]).remove(0);
        assert_eq!(group.recommended, "first");
        let mut wire = serde_json::to_value(&group).unwrap();
        assert_eq!(wire["recommendation_reason"], "decodable");
        assert_eq!(
            serde_json::from_value::<DuplicateGroup>(wire.clone()).unwrap(),
            group
        );
        wire.as_object_mut()
            .unwrap()
            .remove("recommendation_reason");
        group.recommendation_reason = None;
        assert_eq!(
            serde_json::from_value::<DuplicateGroup>(wire.clone()).unwrap(),
            group
        );
        assert_eq!(serde_json::to_value(group).unwrap(), wire);
    }

    fn release(id: &str) -> ReleaseIdentity {
        release_identities(&AlbumTags {
            albums: vec!["Record".into()],
            album_artists: vec!["Artist".into()],
            release_ids: vec![id.into()],
            ..Default::default()
        })
        .remove(0)
    }

    fn slot(release: &ReleaseIdentity, track: u32) -> ArchiveIdentity<'_> {
        ArchiveIdentity::VerifiedRelease {
            release,
            disc: Some(1),
            track: Some(track),
        }
    }

    #[test]
    fn exact_audio_crosses_editions_only_for_duplicate_search() {
        let first = release("ce8bc458-d683-4ae3-a1f1-e0a17b0f07d8");
        let second = release("1f2a8d0f-2124-4c24-b8d0-c7f59e4510b1");
        let mut left = candidate("first/song.wav");
        let mut right = candidate("second/song.wav");
        left.file.media.album = Some("Record".into());
        right.file.media.album = Some("Reissue".into());
        left.pcm = Some("frames".into());
        right.pcm.clone_from(&left.pcm);
        let matches =
            |left_slot, right_slot| archive_evidence(&left, left_slot, &right, right_slot);
        assert_eq!(
            matches(slot(&first, 1), slot(&second, 1)),
            Err(ArchiveMismatch::DifferentRelease)
        );
        assert_eq!(
            matches(slot(&first, 1), slot(&first, 2)),
            Err(ArchiveMismatch::TrackIdentity)
        );
        for (disc, track) in [(None, Some(1)), (Some(1), None), (Some(1), Some(0))] {
            let unverified_slot = ArchiveIdentity::VerifiedRelease {
                release: &first,
                disc,
                track,
            };
            assert_eq!(
                matches(slot(&first, 1), unverified_slot),
                Err(ArchiveMismatch::TrackIdentity)
            );
        }
        assert_eq!(
            matches(slot(&first, 1), ArchiveIdentity::Unverified),
            Err(ArchiveMismatch::UnverifiedRelease)
        );
        assert_eq!(
            matches(slot(&first, 1), slot(&first, 1)),
            Ok(DuplicateEvidence::IdenticalPcm)
        );
        assert_eq!(
            matches(ArchiveIdentity::Single, ArchiveIdentity::Single),
            Err(ArchiveMismatch::UnverifiedRelease)
        );
        assert_eq!(
            groups(&[left, right])[0].pairs[0].evidence,
            DuplicateEvidence::IdenticalPcm
        );
    }

    #[test]
    fn fingerprints_need_track_identity_and_matching_duration() {
        use ArchiveIdentity::Single;

        let mut first = with_print("one", words(19));
        let mut second = with_print("two", words(19));
        let release = release("ce8bc458-d683-4ae3-a1f1-e0a17b0f07d8");
        let same_slot = slot(&release, 1);
        first.file.media.artist = Some("Artist A / Artist B".into());
        assert_eq!(
            archive_evidence(&first, Single, &second, Single),
            Err(ArchiveMismatch::TrackIdentity)
        );
        second.file.media.artist = Some("artist a、artist b".into());
        second.file.media.title = Some("Same title (Live)".into());
        assert_eq!(
            archive_evidence(&first, Single, &second, Single),
            Err(ArchiveMismatch::TrackIdentity)
        );
        assert_eq!(
            archive_evidence(&first, same_slot, &second, same_slot),
            Err(ArchiveMismatch::TrackIdentity)
        );
        second.file.media.title = Some("  Ｓame TITLE ".into());
        assert_eq!(
            archive_evidence(&first, Single, &second, Single),
            Ok(DuplicateEvidence::SimilarAudio)
        );
        assert_eq!(
            archive_evidence(&first, same_slot, &second, same_slot),
            Ok(DuplicateEvidence::SimilarAudio)
        );
        second.file.duration_ms = Some(60_000);
        assert_eq!(
            archive_evidence(&first, Single, &second, Single),
            Err(ArchiveMismatch::DifferentAudio)
        );
        second.file.duration_ms = Some(40_000);
        second.fingerprint = None;
        assert_eq!(
            archive_evidence(&first, same_slot, &second, same_slot),
            Err(ArchiveMismatch::FingerprintUnavailable)
        );
        second.bytes.clone_from(&first.bytes);
        assert_eq!(
            archive_evidence(&first, Single, &second, Single),
            Err(ArchiveMismatch::UnverifiedAudio)
        );
        second.pcm = Some("decoded".into());
        assert_eq!(
            archive_evidence(&first, Single, &second, Single),
            Ok(DuplicateEvidence::IdenticalFile)
        );
        second.file.duration_ms = None;
        assert_eq!(
            archive_evidence(&first, Single, &second, Single),
            Err(ArchiveMismatch::TrackIdentity)
        );
        second.file.duration_ms = first.file.duration_ms;
        second.file.media.artist = None;
        assert_eq!(
            archive_evidence(&first, Single, &second, Single),
            Err(ArchiveMismatch::TrackIdentity)
        );
    }

    #[test]
    fn pcm_matches_rank_each_copy_by_its_own_evidence_then_stable_path() {
        let mut candidates = [
            candidate("old.flac"),
            candidate("new.mp3"),
            candidate("first-lyrics.wav"),
            candidate("more-lyrics.wav"),
        ];
        for candidate in &mut candidates {
            candidate.pcm = Some("frames".into());
        }
        candidates[0].file.lossless = Some(true);
        candidates[0].file.codec = Some("flac".into());
        candidates[0].file.bitrate_kbps = Some(900);
        candidates[1].file.lossless = Some(false);
        candidates[1].file.codec = Some("mp3".into());
        candidates[1].file.bitrate_kbps = Some(128);
        candidates[0].modified_nanos -= 2;
        let result = groups(&candidates);
        assert_eq!(result[0].recommended, "old.flac");
        assert_eq!(
            result[0].recommendation_reason,
            Some(AudioQualityReason::Lossless)
        );

        candidates[2].file.lossless = Some(true);
        candidates[3].file.lossless = Some(true);
        candidates[2].file.media.lyrics_bytes = Some(0);
        candidates[3].file.media.lyrics_bytes = Some(10);
        let result = groups(&candidates);
        assert_eq!(result[0].recommended, "more-lyrics.wav");
        assert_eq!(
            result[0].recommendation_reason,
            Some(AudioQualityReason::ValidLyrics)
        );
        candidates[2].file.media.lyrics_bytes = Some(1);
        candidates.reverse();
        assert_eq!(groups(&candidates)[0].recommended, "first-lyrics.wav");

        candidates[3].modified_nanos += 3;
        let result = groups(&candidates);
        assert_eq!(result[0].recommended, "old.flac");
        assert_eq!(
            result[0].recommendation_reason,
            Some(AudioQualityReason::ModifiedTime)
        );
    }

    #[test]
    fn weak_alignment_matches_codec_changes_and_prefers_audio_quality() {
        let fingerprint = words(21);
        let mut shifted = vec![0; 5];
        shifted.extend(
            fingerprint
                .iter()
                .enumerate()
                .map(|(index, word)| word ^ (1 << (index % 32)) ^ (1 << ((index + 11) % 32))),
        );
        let mut lossless = with_print("original.flac", fingerprint.clone());
        let mut lossy = with_print("transcode.opus", shifted);
        let mut exact_copy = with_print("exact-copy.wav", fingerprint);
        lossless.file.lossless = Some(true);
        exact_copy.file.lossless = Some(true);
        lossless.pcm = Some("frames".into());
        exact_copy.pcm.clone_from(&lossless.pcm);
        exact_copy.modified_nanos += 1;
        lossy.file.lossless = Some(false);
        lossy.file.duration_ms = Some(40_500);
        lossy.modified_nanos += 2;

        let result = groups(&[lossy, lossless, exact_copy]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].recommended, "exact-copy.wav");
        use DuplicateEvidence::{IdenticalPcm, SimilarAudio};
        assert_eq!(
            pairs(&result[0]),
            [
                ("transcode.opus", "original.flac", SimilarAudio),
                ("transcode.opus", "exact-copy.wav", SimilarAudio),
                ("original.flac", "exact-copy.wav", IdenticalPcm),
            ]
        );
    }

    #[test]
    fn weak_chain_does_not_create_a_pair_between_its_endpoints() {
        let fingerprint = words(17);
        let mut first = with_print("first", fingerprint.clone());
        let mut middle = with_print("middle", fingerprint.clone());
        let mut last = with_print("last", fingerprint);
        for candidate in [&mut first, &mut middle, &mut last] {
            candidate.file.media.artist = Some("Artist".into());
        }
        first.file.lossless = Some(true);
        last.file.lossless = Some(true);
        first.modified_nanos += 1;
        middle.file.duration_ms = Some(40_700);
        last.file.duration_ms = Some(41_400);
        use ArchiveIdentity::Single;
        assert!(archive_evidence(&first, Single, &middle, Single).is_ok());
        assert!(archive_evidence(&middle, Single, &last, Single).is_ok());
        assert_eq!(
            archive_evidence(&first, Single, &last, Single),
            Err(ArchiveMismatch::DifferentAudio)
        );
        let select_chain = |first: &Candidate, middle: &Candidate, last: &Candidate| {
            select(
                &[first, middle, last].map(|audio| ArchiveCandidate::new(audio, Single)),
                SelectionMode::Best,
            )
            .unwrap()
        };
        let selection = select_chain(&first, &middle, &last);
        assert_eq!(selection.winner, 0);
        assert_eq!(
            selection
                .peers
                .iter()
                .find(|peer| peer.candidate == 2)
                .unwrap()
                .evidence,
            Err(ArchiveRejection {
                against: 0,
                reason: ArchiveMismatch::DifferentAudio,
            })
        );
        middle.file.lossless = Some(true);
        middle.modified_nanos = first.modified_nanos + 1;
        let selection = select_chain(&first, &middle, &last);
        assert_eq!(selection.winner, 1);
        assert_eq!(
            selection.peers[0].evidence,
            Ok(DuplicateEvidence::SimilarAudio)
        );
        assert_eq!(
            selection
                .peers
                .iter()
                .find(|peer| peer.candidate == 2)
                .unwrap()
                .evidence,
            Err(ArchiveRejection {
                against: 0,
                reason: ArchiveMismatch::DifferentAudio,
            })
        );
        middle.file.lossless = None;
        middle.modified_nanos = last.modified_nanos;
        let result = groups(&[first, middle, last]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].files.len(), 3);
        assert_eq!(result[0].recommended, "first");
        assert_eq!(
            result[0].recommendation_reason,
            Some(AudioQualityReason::Lossless)
        );
        use DuplicateEvidence::SimilarAudio;
        assert_eq!(
            pairs(&result[0]),
            [
                ("first", "middle", SimilarAudio),
                ("middle", "last", SimilarAudio)
            ]
        );
    }

    #[test]
    fn rejects_shared_intros_stationary_audio_and_unrelated_tracks() {
        let fingerprint = words(37);
        let mut same_intro = fingerprint.clone();
        for word in &mut same_intro[225..] {
            // 4.7% whole-track error, but 18.75% in the last quarter.
            *word ^= 0x003f;
        }
        let mut same_intro_more = fingerprint.clone();
        for word in &mut same_intro_more[276..] {
            // A three-second difference in an otherwise very close pair.
            *word ^= 0x0f0f_0303;
        }
        let mut silent_tail = fingerprint.clone();
        silent_tail[75..].fill(0x4422_1100);
        let mut nearly_static = vec![0x4422_1100; 300];
        for word in nearly_static.iter_mut().step_by(7) {
            *word ^= 1;
        }
        let unrelated = words(93);
        assert!(
            groups(&[
                with_print("first", fingerprint),
                with_print("second", same_intro),
                with_print("different-ending", same_intro_more),
                with_print("third", unrelated),
                with_print("tone-1", nearly_static.clone()),
                with_print("tone-2", nearly_static),
                with_print("silent-tail-1", silent_tail.clone()),
                with_print("silent-tail-2", silent_tail),
            ])
            .is_empty()
        );
    }

    #[test]
    fn weak_matching_needs_duration_and_sufficient_overlap() {
        let fingerprint = words(90);
        let full = with_print("full", fingerprint.clone());
        let short = with_print("excerpt", fingerprint[..63].to_vec());
        let mut duration_missing = with_print("unknown-duration", fingerprint.clone());
        duration_missing.file.duration_ms = None;
        let mut wrong_duration = with_print("wrong-duration", fingerprint);
        wrong_duration.file.duration_ms = Some(44_000);
        assert_eq!(full.weak_diagnostic(), None);
        assert_eq!(
            short.weak_diagnostic(),
            Some("fingerprint is too short for weak matching")
        );
        assert_eq!(
            duration_missing.weak_diagnostic(),
            Some("track duration unavailable for weak matching")
        );
        assert_eq!(
            with_print("silence", vec![0; 300]).weak_diagnostic(),
            Some("fingerprint does not vary enough for weak matching")
        );
        assert!(groups(&[full, short, duration_missing, wrong_duration]).is_empty());
    }
}
