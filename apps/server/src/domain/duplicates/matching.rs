use std::collections::{HashMap, HashSet};

use super::{DuplicateEvidence, DuplicateFile, DuplicateGroup, DuplicatePair, DuplicateState};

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
    pub(crate) fn weak_diagnostic(&self) -> Option<&'static str> {
        Fingerprint::from_candidate(self).err()
    }
}

type Edge = (usize, usize, DuplicateEvidence);

/// Candidates are ordered by discovery. Each group and pair preserves that order.
pub fn groups(candidates: &[Candidate]) -> Vec<DuplicateGroup> {
    let mut edges = exact_pairs(candidates);
    let mut exact = Components::new(candidates.len());
    for &(left, right, _) in &edges {
        exact.join(left, right);
    }

    let mut connected = exact.clone();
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
    for (left, right, evidence) in edges {
        pairs[connected.root(left)].push(DuplicatePair {
            left: candidates[left].file.path.clone(),
            right: candidates[right].file.path.clone(),
            evidence,
        });
    }

    let mut result = members
        .into_iter()
        .zip(pairs)
        .filter(|(members, _)| members.len() > 1)
        .map(|(members, pairs)| {
            let first = members[0];
            let keeper = recommend(candidates, &mut exact, &members);
            let group = DuplicateGroup {
                id: first.to_string(),
                files: members
                    .into_iter()
                    .map(|index| candidates[index].file.clone())
                    .collect(),
                pairs,
                recommended: candidates[keeper].file.path.clone(),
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

#[derive(Clone)]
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

type Quality = (Option<bool>, Option<u32>, Option<u16>, Option<u32>);

fn quality(file: &DuplicateFile) -> Quality {
    (
        file.lossless,
        file.sample_rate,
        file.bit_depth,
        file.bitrate_kbps.filter(|_| file.lossless == Some(false)),
    )
}

fn recommend(candidates: &[Candidate], exact: &mut Components, members: &[usize]) -> usize {
    let tie_break = |index: usize| {
        let candidate = &candidates[index];
        (
            candidate.modified_nanos,
            candidate.file.media.lyrics_bytes.is_some(),
            std::cmp::Reverse(index),
        )
    };

    // Exact equality is transitive for the keeper decision. Pick its newest copy independently
    // of how it was encoded, then rank that audio class against the other (weak) matches.
    let mut classes: HashMap<usize, (Quality, usize)> = HashMap::new();
    for &index in members {
        let audio_quality = quality(&candidates[index].file);
        let (best_quality, keeper) = classes
            .entry(exact.root(index))
            .or_insert((audio_quality, index));
        *best_quality = (*best_quality).max(audio_quality);
        if tie_break(index) > tie_break(*keeper) {
            *keeper = index;
        }
    }
    classes
        .into_values()
        .max_by_key(|&(quality, keeper)| (quality, tie_break(keeper)))
        .expect("duplicate group has members")
        .1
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
        let duration = candidate
            .file
            .duration_ms
            .filter(|&duration| duration > 0)
            .ok_or("track duration unavailable for weak matching")?;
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

fn similar(left: &Fingerprint<'_>, right: &Fingerprint<'_>, offset: isize) -> bool {
    let duration_diff = left.duration.abs_diff(right.duration);
    let longer = left.words.len().max(right.words.len());
    if duration_diff > duration_tolerance(left.duration.min(right.duration))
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
    use crate::domain::media::Media;

    fn candidate(path: &str) -> Candidate {
        Candidate {
            file: DuplicateFile {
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
        assert_eq!(group.recommended, "z.flac");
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
    fn equivalent_audio_uses_nanoseconds_then_lyrics_presence_then_discovery() {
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
        candidates[0].file.media.lyrics_bytes = Some(1000);
        candidates[0].modified_nanos += 1;
        candidates[1].file.lossless = Some(false);
        candidates[1].file.codec = Some("mp3".into());
        candidates[1].file.bitrate_kbps = Some(128);
        candidates[2].file.media.lyrics_bytes = Some(0);
        assert_eq!(groups(&candidates)[0].recommended, "old.flac");

        candidates[0].modified_nanos -= 2;
        assert_eq!(groups(&candidates)[0].recommended, "first-lyrics.wav");

        candidates[2].file.media.lyrics_bytes = Some(10);
        candidates[3].file.media.lyrics_bytes = Some(100);
        assert_eq!(groups(&candidates)[0].recommended, "first-lyrics.wav");

        candidates[1].modified_nanos += 1;
        assert_eq!(groups(&candidates)[0].recommended, "new.mp3");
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
        let first = with_print("first", fingerprint.clone());
        let mut middle = with_print("middle", fingerprint.clone());
        let mut last = with_print("last", fingerprint);
        middle.file.duration_ms = Some(40_700);
        last.file.duration_ms = Some(41_400);
        let result = groups(&[first, middle, last]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].files.len(), 3);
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
