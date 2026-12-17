use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    matching::{TrackTable, same_artist, same_title},
    media::Media,
    organization::{normalize, normalized_date},
    refinement::{Catalog, EditableTags, ReleaseDetail, ReleaseSummary},
    source_cache::{Confidence, compatible_dates},
    tagging::{AMBIGUOUS_MATCH, INSUFFICIENT_EVIDENCE, MatchMode, NO_MATCH, text},
};

use super::super::association_used;
use super::{MAX_RELEASE_TRACKS, Providers, search_query};

const MAX_EDITION_LOOKUPS: usize = 8;
const MAX_RELAXED_COMPARISONS: usize = MAX_RELEASE_TRACKS * 32;

#[derive(Clone, Copy)]
pub(crate) struct AlbumQuery<'a> {
    pub title: &'a str,
    pub artist: Option<&'a str>,
    pub date: Option<&'a str>,
    pub tracks: &'a [Media],
    pub verified: Option<(&'a str, Confidence)>,
    pub native_release: bool,
    // The value marks IDs from persisted associations for lookup diagnostics.
    pub hints: &'a BTreeMap<String, bool>,
    pub mode: MatchMode,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AlbumMatch {
    pub album_id: String,
    pub title: String,
    pub artist: Option<String>,
    pub date: Option<String>,
    pub confidence: Confidence,
    pub multi_disc: bool,
    pub matched_tracks: Vec<usize>,
    tracks: Vec<AlbumTrack>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct AlbumTrack {
    disc: Option<u32>,
    track: Option<u32>,
    title: Option<String>,
    artist: Option<String>,
}

impl AlbumMatch {
    pub(crate) fn table(&self) -> Option<TrackTable> {
        TrackTable::from_rows(self.tracks.iter().map(|row| {
            (
                row.disc,
                row.track,
                row.title.as_deref(),
                row.artist.clone(),
            )
        }))
    }
}

type Verdict = Result<super::AlbumMatch, &'static str>;

#[derive(Clone, Copy)]
struct Evidence<'a> {
    title: &'a str,
    artist: Option<&'a str>,
    date: Option<&'a str>,
    tracks: &'a [Media],
}

enum Edition {
    Candidate(ReleaseDetail),
    Different,
    Uncertain,
    NeedsTrackTable,
}

impl Providers {
    pub(crate) async fn album_info(
        &self,
        source: Catalog,
        query: AlbumQuery<'_>,
    ) -> Result<Verdict> {
        let Ok(title) = search_query(query.title) else {
            return Ok(Err(INSUFFICIENT_EVIDENCE));
        };
        let evidence = Evidence {
            title,
            artist: query.artist.and_then(text),
            date: query.date,
            tracks: query.tracks,
        };
        let mut ids: BTreeSet<&str> = query.hints.keys().map(String::as_str).collect();
        if let Some((id, _)) = query.verified {
            ids.insert(id);
        }
        if ids.len() > MAX_EDITION_LOOKUPS {
            return Ok(Err(INSUFFICIENT_EVIDENCE));
        }

        let mut prior = BTreeMap::new();
        if let Some((id, confidence)) = query.verified
            && ids.len() == 1
            && confidence.permits(query.mode)
        {
            note_association(source, query.hints, id);
            let detail = if source == Catalog::Musicbrainz {
                self.musicbrainz_naming_detail(Uuid::parse_str(id)?).await?
            } else {
                self.release_detail(source, id)
                    .await?
                    .map(|detail| (detail, true))
            };
            let rejected = match detail {
                Some((detail, complete))
                    if detail.release.source == source && detail.release.id == id =>
                {
                    let strict_title =
                        same_title(evidence.title, &detail.release.title, MatchMode::Strict);
                    let relaxed_title = query.mode == MatchMode::Relaxed
                        && same_title(evidence.title, &detail.release.title, MatchMode::Relaxed);
                    let native_id = source == Catalog::Musicbrainz && query.native_release;
                    let native_subset = native_id
                        && !evidence.tracks.is_empty()
                        && evidence.tracks.len() < detail.tracks.len();
                    let table = if strict_title || relaxed_title {
                        verified_table(
                            evidence.tracks,
                            &detail.tracks,
                            query.mode,
                            confidence,
                            native_subset,
                        )
                    } else {
                        VerifiedTable::Different
                    };
                    if (table == VerifiedTable::Compatible
                        || native_subset && table == VerifiedTable::CountMismatch)
                        && (strict_title
                            || relaxed_title && (confidence != Confidence::Strict || native_id))
                    {
                        // Independent agreement from all members already identifies the edition.
                        // Its artist and date are available to the caller for naming.
                        let mut matched =
                            album_match(&detail, confidence, (0..evidence.tracks.len()).collect());
                        matched.multi_disc &= complete && strict_title;
                        return Ok(Ok(matched));
                    }
                    if table == VerifiedTable::Different
                        || table == VerifiedTable::CountMismatch && query.mode == MatchMode::Strict
                    {
                        Edition::Different
                    } else if source == Catalog::Musicbrainz {
                        // This lookup did not require a complete MusicBrainz track table.
                        // Validate completeness if the independent search finds this ID again.
                        Edition::NeedsTrackTable
                    } else {
                        evidence.check_edition(detail, query.mode, source)
                    }
                }
                _ => Edition::Uncertain,
            };
            prior.insert(id.to_owned(), rejected);
        }

        if evidence.tracks.is_empty()
            || evidence.tracks.len() > MAX_RELEASE_TRACKS
            || !evidence
                .tracks
                .iter()
                .any(|row| row.title.as_deref().and_then(text).is_some())
        {
            return Ok(Err(INSUFFICIENT_EVIDENCE));
        }
        for id in ids {
            if !prior.contains_key(id) {
                note_association(source, query.hints, id);
                let edition = self.album_edition(source, id, evidence, query.mode).await?;
                prior.insert(id.to_owned(), edition);
            }
        }
        if prior.len() > 1 {
            return Ok(choose_edition(evidence, prior.values(), query.mode));
        }
        if !prior.is_empty()
            && let Ok(matched) = choose_edition(evidence, prior.values(), MatchMode::Strict)
        {
            return Ok(Ok(matched));
        }

        let search = if source == Catalog::Musicbrainz {
            self.musicbrainz_date_search(title).await?
        } else {
            self.complete_album_search(source, title).await?
        };
        let Some(search) = search else {
            return Ok(Err(INSUFFICIENT_EVIDENCE));
        };
        let mut seen = BTreeSet::new();
        if search
            .iter()
            .any(|release| release.source != source || !seen.insert(&release.id))
        {
            return Ok(Err(INSUFFICIENT_EVIDENCE));
        }
        let ids: Vec<_> = search
            .into_iter()
            .filter(|release| same_title(title, &release.title, query.mode))
            .map(|release| release.id)
            .collect();
        // Reuse completed edition checks even with cache bypass. A prior
        // MusicBrainz header may still need a validated track table.
        let new_ids = ids.iter().filter(|id| !prior.contains_key(*id)).count();
        if new_ids + prior.len() > MAX_EDITION_LOOKUPS {
            return Ok(Err(INSUFFICIENT_EVIDENCE));
        }
        let mut editions = Vec::with_capacity(ids.len());
        for id in ids {
            let edition = match prior.remove(&id) {
                Some(Edition::NeedsTrackTable) | None => {
                    self.album_edition(source, &id, evidence, query.mode)
                        .await?
                }
                Some(edition) => edition,
            };
            editions.push(edition);
        }
        Ok(choose_edition(evidence, &editions, query.mode))
    }

    fn album_edition(
        &self,
        source: Catalog,
        id: &str,
        evidence: Evidence<'_>,
        mode: MatchMode,
    ) -> impl Future<Output = Result<Edition>> {
        Box::pin(self.resolve_album_edition(source, id, evidence, mode))
    }

    async fn resolve_album_edition(
        &self,
        source: Catalog,
        id: &str,
        evidence: Evidence<'_>,
        mode: MatchMode,
    ) -> Result<Edition> {
        let detail = if source == Catalog::Musicbrainz {
            self.musicbrainz_date_detail(Uuid::parse_str(id)?).await?
        } else {
            Box::pin(self.release_detail(source, id)).await?
        };
        let Some(detail) = detail else {
            return Ok(Edition::Uncertain);
        };
        if detail.release.source != source || detail.release.id != id {
            return Ok(Edition::Uncertain);
        }
        Ok(evidence.check_edition(detail, mode, source))
    }
}

fn note_association(source: Catalog, hints: &BTreeMap<String, bool>, id: &str) {
    if hints.get(id) == Some(&true) {
        association_used(source);
    }
}

impl Evidence<'_> {
    fn matches_edition(self, release: &ReleaseSummary, mode: MatchMode) -> bool {
        same_title(self.title, &release.title, mode)
            && compatible_dates(self.date, release.date.as_deref())
    }

    fn check_edition(self, detail: ReleaseDetail, mode: MatchMode, source: Catalog) -> Edition {
        if !self.matches_edition(&detail.release, mode)
            || !artists_agree(self.artist, detail.release.artist.as_deref(), mode)
        {
            return Edition::Different;
        }
        if detail.tracks.is_empty()
            || detail.tracks.len() > MAX_RELEASE_TRACKS
            || detail.tracks.iter().any(|row| {
                row.title.as_deref().and_then(text).is_none()
                    || source == Catalog::Musicbrainz && row.track.is_none()
            })
            || !distinct_positions(&detail.tracks)
        {
            return Edition::Uncertain;
        }
        Edition::Candidate(detail)
    }
}

fn choose_edition<'a>(
    evidence: Evidence<'_>,
    editions: impl IntoIterator<Item = &'a Edition>,
    mode: MatchMode,
) -> Verdict {
    let mut strict = None;
    let mut missing = false;
    let mut unreadable = false;
    let mut candidates = Vec::new();
    for edition in editions {
        let detail = match edition {
            Edition::Candidate(detail) => detail,
            Edition::Different => continue,
            Edition::Uncertain | Edition::NeedsTrackTable => {
                unreadable = true;
                continue;
            }
        };
        match strict_edition(evidence, detail) {
            Strict::Confirmed => {
                if strict.replace(detail).is_some() {
                    return Err(AMBIGUOUS_MATCH);
                }
            }
            Strict::Incomplete => missing = true,
            Strict::Different => {}
        }
        candidates.push(detail);
    }
    if unreadable || strict.is_some() && missing {
        return Err(INSUFFICIENT_EVIDENCE);
    }
    if let Some(detail) = strict {
        return Ok(album_match(
            detail,
            Confidence::Strict,
            (0..evidence.tracks.len()).collect(),
        ));
    }
    if mode == MatchMode::Relaxed {
        return relaxed_edition(evidence, candidates, missing);
    }
    Err(if missing {
        INSUFFICIENT_EVIDENCE
    } else {
        NO_MATCH
    })
}

#[derive(Debug, PartialEq, Eq)]
enum Strict {
    Confirmed,
    Different,
    Incomplete,
}

fn strict_edition(evidence: Evidence<'_>, detail: &ReleaseDetail) -> Strict {
    let mode = MatchMode::Strict;
    let artist = detail.release.artist.as_deref().and_then(text);
    if !evidence.matches_edition(&detail.release, mode)
        || !artists_agree(evidence.artist, artist, mode)
        || evidence.tracks.len() != detail.tracks.len()
    {
        return Strict::Different;
    }
    let local: Vec<_> = evidence.tracks.iter().map(Track::from).collect();
    let remote: Vec<_> = detail.tracks.iter().map(Track::from).collect();
    let multi_disc = local
        .iter()
        .chain(&remote)
        .any(|track| track.disc > Some(1));
    let (Some(local), Some(remote)) = (
        positioned(&local, multi_disc),
        positioned(&remote, multi_disc),
    ) else {
        return Strict::Incomplete;
    };
    let mut missing = evidence.artist.is_some() && artist.is_none();
    for (position, track) in &local {
        let Some(peer) = remote.get(position) else {
            return Strict::Different;
        };
        if !tracks_agree(*track, *peer, mode) {
            return Strict::Different;
        }
        missing |= track.title.is_none() || track.artist.is_some() && peer.artist.is_none();
        missing |= local.len() == 1 && evidence.artist.is_none() && track.artist.is_none();
    }
    if missing {
        Strict::Incomplete
    } else {
        Strict::Confirmed
    }
}

#[derive(Clone, Copy)]
struct Track<'a> {
    title: Option<&'a str>,
    artist: Option<&'a str>,
    disc: Option<u32>,
    number: Option<u32>,
}

impl<'a> From<&'a Media> for Track<'a> {
    fn from(row: &'a Media) -> Self {
        Self::new(
            row.title.as_deref(),
            row.artist.as_deref(),
            row.disc,
            row.track,
        )
    }
}

impl<'a> From<&'a EditableTags> for Track<'a> {
    fn from(row: &'a EditableTags) -> Self {
        Self::new(
            row.title.as_deref(),
            row.artist.as_deref(),
            row.disc,
            row.track,
        )
    }
}

impl<'a> Track<'a> {
    fn new(
        title: Option<&'a str>,
        artist: Option<&'a str>,
        disc: Option<u32>,
        number: Option<u32>,
    ) -> Self {
        Self {
            title: title.and_then(text),
            artist: artist.and_then(text),
            disc: disc.filter(|number| *number > 0),
            number: number.filter(|number| *number > 0),
        }
    }

    fn position(self, multi_disc: bool) -> Option<(u32, u32)> {
        let disc = self.disc.or_else(|| (!multi_disc).then_some(1))?;
        Some((disc, self.number?))
    }
}

fn positioned<'a>(
    tracks: &[Track<'a>],
    multi_disc: bool,
) -> Option<BTreeMap<(u32, u32), Track<'a>>> {
    let by_position: BTreeMap<_, _> = tracks
        .iter()
        .map(|&track| Some((track.position(multi_disc)?, track)))
        .collect::<Option<_>>()?;
    (by_position.len() == tracks.len()).then_some(by_position)
}

fn distinct_positions(tracks: &[EditableTags]) -> bool {
    let multi_disc = tracks.iter().any(|track| track.disc > Some(1));
    let mut seen = BTreeSet::new();
    tracks
        .iter()
        .filter_map(|row| Track::from(row).position(multi_disc))
        .all(|position| seen.insert(position))
}

#[derive(Debug, PartialEq, Eq)]
enum VerifiedTable {
    Compatible,
    Incomplete,
    CountMismatch,
    Different,
}

fn verified_table(
    local: &[Media],
    remote: &[EditableTags],
    mode: MatchMode,
    confidence: Confidence,
    native_subset: bool,
) -> VerifiedTable {
    // A verified edition, notably a MusicBrainz ID, can provide only its header.
    if remote.is_empty() {
        return VerifiedTable::Compatible;
    }
    let count_matches = local.len() == remote.len();
    let multi_disc =
        local.iter().any(|row| row.disc > Some(1)) || remote.iter().any(|row| row.disc > Some(1));
    let mut by_position = BTreeMap::new();
    let mut incomplete = false;
    for track in remote.iter().map(Track::from) {
        incomplete |= track.title.is_none();
        let Some(position) = track.position(multi_disc) else {
            incomplete = true;
            continue;
        };
        if by_position.insert(position, track).is_some() {
            return VerifiedTable::Different;
        }
    }
    let all_positions = by_position.len() == remote.len();
    let mut seen = BTreeSet::new();
    for track in local.iter().map(Track::from) {
        let Some(position) = track.position(multi_disc) else {
            continue;
        };
        if !seen.insert(position) {
            return VerifiedTable::Different;
        }
        if let Some(&peer) = by_position.get(&position) {
            if !tracks_agree(track, peer, mode) {
                return VerifiedTable::Different;
            }
            incomplete |= track.artist.is_some() && peer.artist.is_none();
            incomplete |=
                confidence == Confidence::Strict && !tracks_agree(track, peer, MatchMode::Strict);
        } else if all_positions && (count_matches || native_subset) {
            return VerifiedTable::Different;
        }
    }
    if incomplete {
        VerifiedTable::Incomplete
    } else if !count_matches {
        VerifiedTable::CountMismatch
    } else {
        VerifiedTable::Compatible
    }
}

fn tracks_agree(local: Track<'_>, remote: Track<'_>, mode: MatchMode) -> bool {
    local
        .title
        .zip(remote.title)
        .is_none_or(|(a, b)| same_title(a, b, mode))
        && artists_agree(local.artist, remote.artist, mode)
}

fn artists_agree(local: Option<&str>, remote: Option<&str>, mode: MatchMode) -> bool {
    local
        .zip(remote.and_then(text))
        .is_none_or(|(a, b)| same_artist(a, b, mode))
}

struct Ranked<'a> {
    detail: &'a ReleaseDetail,
    score: usize,
    possible_score: usize,
    tracks: Vec<usize>,
    enough: bool,
}

fn relaxed_edition(
    evidence: Evidence<'_>,
    candidates: Vec<&ReleaseDetail>,
    missing: bool,
) -> Verdict {
    let local: Vec<_> = evidence.tracks.iter().map(Track::from).collect();
    let mut ranked = Vec::new();
    for detail in candidates {
        let remote: Vec<_> = detail.tracks.iter().map(Track::from).collect();
        let Some((matches, unresolved)) = relaxed_tracks(&local, &remote)? else {
            continue;
        };
        if matches.is_empty() && unresolved == 0 {
            continue;
        }
        let artist = evidence
            .artist
            .zip(detail.release.artist.as_deref().and_then(text));
        let score = matches.iter().map(|(_, track)| track.score).sum::<usize>()
            + 2 * usize::from(same_title(
                evidence.title,
                &detail.release.title,
                MatchMode::Strict,
            ))
            + artist.map_or(0, |(a, b)| {
                1 + usize::from(same_artist(a, b, MatchMode::Strict))
            });
        // Require at least half the local tracks. A single confirmed track
        // also needs artist evidence and strong title or position evidence.
        let enough = matches.len() >= local.len().div_ceil(2)
            && (matches.len() > 1
                || matches[0].1.score >= 8 && (artist.is_some() || matches[0].1.artist));
        ranked.push(Ranked {
            detail,
            score,
            possible_score: score + unresolved,
            tracks: matches.into_iter().map(|(index, _)| index).collect(),
            enough,
        });
    }
    ranked.sort_unstable_by_key(|candidate| std::cmp::Reverse(candidate.score));
    let mut ranked = ranked.into_iter();
    let Some(best) = ranked.next() else {
        return Err(if missing {
            INSUFFICIENT_EVIDENCE
        } else {
            NO_MATCH
        });
    };
    if !best.enough {
        return Err(INSUFFICIENT_EVIDENCE);
    }
    // Demand a fixed and proportional margin. Weak candidates still compete
    // when they have verified track matches.
    let margin = 3.max(best.score.div_ceil(10));
    if ranked.any(|other| best.score < other.possible_score + margin) {
        return Err(AMBIGUOUS_MATCH);
    }
    Ok(album_match(best.detail, Confidence::Relaxed, best.tracks))
}

#[derive(Clone, Copy)]
struct Claim {
    index: usize,
    score: usize,
    artist: bool,
    tied: bool,
}

fn offer(best: &mut Option<Claim>, offer: Claim) {
    match best {
        Some(current) if current.score > offer.score => {}
        Some(current) if current.score == offer.score => current.tied = true,
        _ => *best = Some(offer),
    }
}

type TrackClaims = (Vec<(usize, Claim)>, usize);

fn relaxed_tracks(
    local: &[Track<'_>],
    remote: &[Track<'_>],
) -> Result<Option<TrackClaims>, &'static str> {
    let mut by_number = BTreeMap::<u32, Vec<usize>>::new();
    let mut by_title = BTreeMap::<String, Vec<usize>>::new();
    let mut unnumbered = Vec::new();
    let all: Vec<_> = (0..remote.len()).collect();
    for (index, track) in remote.iter().enumerate() {
        if let Some(number) = track.number {
            by_number.entry(number).or_default().push(index);
        } else {
            unnumbered.push(index);
        }
        if let Some(title) = track.title {
            by_title.entry(normalize(title)).or_default().push(index);
        }
    }
    let mut local_best = vec![None; local.len()];
    let mut remote_best = vec![None; remote.len()];
    let mut budget = MAX_RELAXED_COMPARISONS;
    for (index, &track) in local.iter().enumerate() {
        let Some(title) = track.title else { continue };
        let (numbered, rest) = match track.number {
            Some(number) => (
                by_number.get(&number).map_or(&[][..], Vec::as_slice),
                &unnumbered[..],
            ),
            None => (&all[..], &[][..]),
        };
        for &peer in numbered.iter().chain(rest) {
            budget = budget.checked_sub(1).ok_or(INSUFFICIENT_EVIDENCE)?;
            let Some(claim) = track_match(track, remote[peer], peer) else {
                continue;
            };
            offer(&mut local_best[index], claim);
            offer(&mut remote_best[peer], Claim { index, ..claim });
        }
        if local_best[index].is_none()
            && let Some(peers) = by_title.get(&normalize(title))
        {
            // A known song at a different position distinguishes an edition.
            // A song absent from the remote table leaves this member unmatched.
            for &peer in peers {
                budget = budget.checked_sub(1).ok_or(INSUFFICIENT_EVIDENCE)?;
                let other = remote[peer];
                if conflicting_position(track, other)
                    && artists_agree(track.artist, other.artist, MatchMode::Relaxed)
                {
                    return Ok(None);
                }
            }
        }
    }
    let mut matches = Vec::new();
    let mut unresolved = 0;
    for (index, claim) in local_best.into_iter().enumerate() {
        let Some(claim) = claim else { continue };
        if !claim.tied
            && remote_best[claim.index]
                .is_some_and(|reverse| !reverse.tied && reverse.index == index)
        {
            matches.push((index, claim));
        } else {
            // A repeated title without enough identifying fields cannot be
            // reported as confirmed, but a competing edition may still fit.
            unresolved += claim.score;
        }
    }
    Ok(Some((matches, unresolved)))
}

fn conflicting_position(local: Track<'_>, remote: Track<'_>) -> bool {
    local.disc.zip(remote.disc).is_some_and(|(a, b)| a != b)
        || local.number.zip(remote.number).is_some_and(|(a, b)| a != b)
}

fn track_match(local: Track<'_>, remote: Track<'_>, index: usize) -> Option<Claim> {
    let mode = MatchMode::Relaxed;
    let (title, peer_title) = local.title.zip(remote.title)?;
    if conflicting_position(local, remote)
        || !same_title(title, peer_title, mode)
        || !artists_agree(local.artist, remote.artist, mode)
    {
        return None;
    }
    let artist = local.artist.zip(remote.artist);
    let score = 4
        + 2 * usize::from(same_title(title, peer_title, MatchMode::Strict))
        + 2 * usize::from(local.number.is_some() && local.number == remote.number)
        + artist.map_or(0, |(a, b)| {
            1 + usize::from(same_artist(a, b, MatchMode::Strict))
        });
    Some(Claim {
        index,
        score,
        artist: artist.is_some(),
        tied: false,
    })
}

fn album_match(
    detail: &ReleaseDetail,
    confidence: Confidence,
    matched_tracks: Vec<usize>,
) -> AlbumMatch {
    let release = &detail.release;
    let multi_disc = confidence != Confidence::Relaxed
        && detail
            .tracks
            .iter()
            .all(|row| row.disc > Some(0) && row.track > Some(0))
        && detail.tracks.iter().any(|row| row.disc == Some(1))
        && detail.tracks.iter().any(|row| row.disc > Some(1));
    let mut matched = AlbumMatch {
        album_id: release.id.clone(),
        title: release.title.clone(),
        artist: release.artist.as_deref().and_then(text).map(str::to_owned),
        date: release.date.as_deref().and_then(normalized_date),
        confidence,
        multi_disc,
        matched_tracks,
        tracks: detail
            .tracks
            .iter()
            .map(|row| AlbumTrack {
                disc: row.disc,
                track: row.track,
                title: row.title.clone(),
                artist: row
                    .artist
                    .as_deref()
                    .map(crate::domain::organization::normalized_artist),
            })
            .collect(),
    };
    matched.multi_disc = multi_disc && matched.table().is_some();
    matched
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_verified_numbered_release_table_proves_multiple_discs() {
        let mut detail = ReleaseDetail {
            release: ReleaseSummary {
                source: Catalog::Musicbrainz,
                id: "edition".into(),
                title: "Record".into(),
                artist: None,
                date: None,
                country: None,
                catalog_number: None,
                format: None,
            },
            tracks: [1, 2]
                .into_iter()
                .map(|disc| EditableTags {
                    title: Some(format!("Song {disc}")),
                    disc: Some(disc),
                    track: Some(1),
                    ..Default::default()
                })
                .collect(),
        };
        for confidence in [Confidence::Manual, Confidence::Strict] {
            assert!(album_match(&detail, confidence, vec![0]).multi_disc);
        }
        assert!(!album_match(&detail, Confidence::Relaxed, vec![0]).multi_disc);
        for disc in [None, Some(0), Some(1)] {
            detail.tracks[1].disc = disc;
            assert!(!album_match(&detail, Confidence::Strict, vec![0]).multi_disc);
        }
        detail.tracks[1].disc = Some(2);
        detail.tracks[1].track = None;
        assert!(!album_match(&detail, Confidence::Strict, vec![0]).multi_disc);
        detail.tracks.clear();
        assert!(!album_match(&detail, Confidence::Strict, vec![0]).multi_disc);
    }

    fn track(title: &'static str, disc: Option<u32>, number: Option<u32>) -> Track<'static> {
        Track::new(Some(title), Some("Artist"), disc, number)
    }

    #[test]
    fn verified_track_table_accepts_headers_and_records_conflicts_in_nonempty_tables() {
        let local: Vec<_> = ["First", "Second", "Last"]
            .into_iter()
            .enumerate()
            .map(|(index, title)| Media {
                title: Some(title.into()),
                track: Some(index as u32 + 1),
                album_artist: Some("Local album artist".into()),
                ..Default::default()
            })
            .collect();
        let mut remote: Vec<_> = local
            .iter()
            .map(|track| EditableTags {
                title: track.title.clone(),
                disc: Some(1),
                track: track.track,
                album_artist: Some("Provider album artist".into()),
                ..Default::default()
            })
            .collect();
        let mode = MatchMode::Strict;
        let check =
            |rows: &[EditableTags]| verified_table(&local, rows, mode, Confidence::Strict, false);
        assert_eq!(check(&[]), VerifiedTable::Compatible);
        assert_eq!(check(&remote), VerifiedTable::Compatible);
        assert_eq!(check(&remote[..2]), VerifiedTable::CountMismatch);

        let mut expanded = remote.clone();
        expanded.push(EditableTags {
            title: Some("Bonus".into()),
            track: Some(4),
            ..remote[2].clone()
        });
        assert_eq!(check(&expanded), VerifiedTable::CountMismatch);

        remote[2].track = Some(4);
        assert_eq!(check(&remote), VerifiedTable::Different);
        remote[2].track = Some(2);
        assert_eq!(check(&remote), VerifiedTable::Different);
        remote[2].track = Some(3);

        remote.swap(1, 2);
        remote[1].track = Some(2);
        remote[2].track = Some(3);
        assert_eq!(check(&remote), VerifiedTable::Different);
        assert_eq!(check(&remote[..2]), VerifiedTable::Different);
    }

    #[test]
    fn missing_remote_fields_do_not_give_a_complete_verified_table() {
        let mut local = [Media {
            track: Some(1),
            title: Some("Track".into()),
            artist: Some("Performer".into()),
            ..Default::default()
        }];
        let mut remote = [EditableTags {
            track: Some(1),
            title: Some("Track".into()),
            ..Default::default()
        }];
        let mode = MatchMode::Strict;
        let confidence = Confidence::Strict;
        assert_eq!(
            verified_table(&local, &remote, mode, confidence, false),
            VerifiedTable::Incomplete
        );

        remote[0].artist = Some("Someone else".into());
        assert_eq!(
            verified_table(&local, &remote, mode, confidence, false),
            VerifiedTable::Different
        );

        local[0].artist = None;
        local[0].title = None;
        assert_eq!(
            verified_table(&local, &remote, mode, confidence, false),
            VerifiedTable::Compatible
        );

        remote[0].title = None;
        assert_eq!(
            verified_table(&local, &remote, mode, confidence, false),
            VerifiedTable::Incomplete
        );
    }

    #[test]
    fn strict_positions_allow_an_implicit_single_disc_only() {
        let unnumbered_disc = track("Title", None, Some(1));
        let explicit_disc = track("Another Title", Some(1), Some(1));
        assert!(positioned(&[unnumbered_disc], false).is_some());
        assert!(positioned(&[unnumbered_disc], true).is_none());
        assert!(positioned(&[unnumbered_disc, explicit_disc], false).is_none());
    }

    #[test]
    fn relaxed_tracks_do_not_share_a_song_between_ambiguous_local_members() {
        let repeated = track("Title", None, None);
        let titled = track("Title", Some(1), Some(1));
        let other = track("Other", Some(1), Some(2));
        let (matched, unresolved) = relaxed_tracks(&[repeated, repeated, other], &[titled, other])
            .unwrap()
            .unwrap();
        assert_eq!(
            matched.iter().map(|&(index, _)| index).collect::<Vec<_>>(),
            [2]
        );
        assert!(unresolved > 0);
    }

    #[test]
    fn relaxed_tracks_prefer_the_only_positioned_match_with_the_same_title() {
        let local = track("Title", Some(1), Some(2));
        let position_unknown = track("Title", Some(1), None);
        let wrong_disc = track("Title", Some(2), Some(2));
        let wrong_number = track("Title", Some(1), Some(3));
        let (matched, unresolved) = relaxed_tracks(
            &[local],
            &[position_unknown, wrong_disc, local, wrong_number],
        )
        .unwrap()
        .unwrap();
        assert_eq!(matched.len(), 1);
        assert_eq!((matched[0].0, matched[0].1.index), (0, 2));
        assert_eq!(unresolved, 0);
    }
}
