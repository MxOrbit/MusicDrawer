use std::sync::Arc;

use super::{
    organization::{normalize, normalized_artist, normalized_date},
    refinement::EditableTags,
    source_cache::{Confidence, MatchedSource, compatible_dates},
    tagging::{MatchMode, TagField, TagValues, text},
};

pub(crate) fn same_title(left: &str, right: &str, mode: MatchMode) -> bool {
    let left = normalize(left);
    let right = normalize(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    if mode == MatchMode::Strict {
        return false;
    }
    let left = fold_title(&left);
    let right = fold_title(&right);
    if left == right {
        return !left.is_empty();
    }
    // Permit one spelling error in a long word. Never drop a word such as
    // "Live", an edition number or a parenthesized version suffix.
    let mut other = right.split_whitespace();
    let mut changed = false;
    for word in left.split_whitespace() {
        let Some(candidate) = other.next() else {
            return false;
        };
        if word != candidate {
            if changed || !one_letter_difference(word, candidate) {
                return false;
            }
            changed = true;
        }
    }
    changed && other.next().is_none()
}

fn fold_title(value: &str) -> String {
    value
        .replace(['’', '‘', 'ʼ', '\'', '“', '”', '"'], "")
        .split([
            ' ', '-', '–', '—', '‐', '‑', '_', ':', ',', '!', '?', '.', '。', '、',
        ])
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn one_letter_difference(left: &str, right: &str) -> bool {
    if !left.chars().chain(right.chars()).all(char::is_alphabetic) {
        return false;
    }
    let (a, b) = (left.chars().count(), right.chars().count());
    if a.min(b) < 6 || a.abs_diff(b) > 1 {
        return false;
    }
    let mut left = left.chars().peekable();
    let mut right = right.chars().peekable();
    while left.peek().is_some() && left.peek() == right.peek() {
        left.next();
        right.next();
    }
    if a >= b {
        left.next();
    }
    if b >= a {
        right.next();
    }
    left.eq(right)
}

pub(crate) fn same_artist(left: &str, right: &str, mode: MatchMode) -> bool {
    let left = normalized_artist(left);
    let right = normalized_artist(right);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right || mode == MatchMode::Strict {
        return left == right;
    }
    // Compare complete names in a collaboration or explicit alias. A shared
    // first name or a substring of an unrelated name is insufficient.
    let names = |value: &str| {
        let credits = value
            .replace(" feat. ", "\0")
            .replace(" feat ", "\0")
            .replace(" ft. ", "\0")
            .replace(" featuring ", "\0")
            .replace(" aka ", "\0");
        credits
            .split(['\0', '(', ')'])
            .filter_map(text)
            .map(fold_title)
            .filter(|name| !name.is_empty())
            .collect::<Vec<_>>()
    };
    let right = names(&right);
    names(&left).iter().any(|name| right.contains(name))
}

/// A selected song alone cannot distinguish editions that reordered other
/// tracks. Compare normalized tables without retaining provider responses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrackTable {
    titles: blake3::Hash,
    artists: Arc<[Option<blake3::Hash>]>,
}

impl TrackTable {
    pub(crate) fn from_tracks(tracks: &[EditableTags]) -> Option<Self> {
        Self::from_rows(tracks.iter().map(|track| {
            (
                track.disc,
                track.track,
                track.title.as_deref(),
                track.artist.as_deref().map(normalized_artist),
            )
        }))
    }

    pub(crate) fn from_rows<'a>(
        rows: impl Iterator<Item = (Option<u32>, Option<u32>, Option<&'a str>, Option<String>)>,
    ) -> Option<Self> {
        let mut positions = std::collections::BTreeMap::new();
        for (disc, track, title, artist) in rows {
            let position = (disc.unwrap_or(1), track?);
            let title = normalize(text(title?)?);
            if positions.insert(position, (title, artist)).is_some() {
                return None;
            }
        }
        if positions.is_empty() {
            return None;
        }
        let mut titles = blake3::Hasher::new();
        let mut credits = Vec::with_capacity(positions.len());
        for (position, (title, artist)) in positions {
            serde_json::to_writer(&mut titles, &(position, title)).ok()?;
            credits.push(
                artist
                    .as_deref()
                    .and_then(text)
                    .map(|name| blake3::hash(name.as_bytes())),
            );
        }
        Some(Self {
            titles: titles.finalize(),
            artists: credits.into(),
        })
    }
}

pub(crate) struct Candidate {
    pub matched: MatchedSource,
    pub track: EditableTags,
    pub table: Option<TrackTable>,
}

/// Retain only identifying metadata from sources that supplied a requested
/// value. Neither raw assets nor matches that yielded nothing constrain the next
/// lookup. Keep every contributor, since a missing date can mask two reissues.
#[derive(Clone, Default)]
pub(crate) struct Contributions {
    releases: Vec<TagValues>,
    table: Option<TrackTable>,
    locked: bool,
}

impl Contributions {
    pub(crate) fn check_table(&self, table: Option<&TrackTable>) -> Result<(), &'static str> {
        if self.releases.is_empty() {
            return Ok(());
        }
        let (Some(previous), Some(next)) = (&self.table, table) else {
            return Err("insufficient_evidence");
        };
        if previous.titles != next.titles
            || previous
                .artists
                .iter()
                .zip(next.artists.iter())
                .any(|(a, b)| a.zip(*b).is_some_and(|(a, b)| a != b))
        {
            return Err("different_release");
        }
        Ok(())
    }

    fn record_table(&mut self, table: Option<TrackTable>) {
        let Some(next) = table else { return };
        let Some(previous) = &mut self.table else {
            self.table = Some(next);
            return;
        };
        // Keep the union of known credits. One absent name cannot hide an
        // explicit contradiction at this or another position on a later source.
        for (known, incoming) in Arc::make_mut(&mut previous.artists)
            .iter_mut()
            .zip(next.artists.iter())
        {
            if known.is_none() {
                *known = *incoming;
            }
        }
    }

    pub(crate) fn locked(&self) -> bool {
        self.locked
    }

    pub(crate) fn check(
        &self,
        confidence: Confidence,
        candidate: &TagValues,
    ) -> Result<(), &'static str> {
        if self.locked {
            return Err("relaxed_release_locked");
        }
        if confidence == Confidence::Relaxed && !self.releases.is_empty() {
            return Err("strict_match_required");
        }
        let compatible = self.releases.iter().all(|prior| {
            let strict = MatchMode::Strict;
            prior
                .album
                .as_deref()
                .zip(candidate.album.as_deref())
                .is_some_and(|(a, b)| same_title(a, b, strict))
                && prior
                    .album_artist
                    .as_deref()
                    .zip(candidate.album_artist.as_deref())
                    .is_none_or(|(a, b)| same_artist(a, b, strict))
                && compatible_dates(prior.date.as_deref(), candidate.date.as_deref())
                && prior
                    .title
                    .as_deref()
                    .zip(candidate.title.as_deref())
                    .is_none_or(|(a, b)| same_title(a, b, strict))
                && prior
                    .artist
                    .as_deref()
                    .zip(candidate.artist.as_deref())
                    .is_none_or(|(a, b)| same_artist(a, b, strict))
                && prior.track.zip(candidate.track).is_none_or(|(a, b)| a == b)
                && prior.disc.zip(candidate.disc).is_none_or(|(a, b)| a == b)
        });
        compatible.then_some(()).ok_or("different_release")
    }

    pub(crate) fn take_fields(
        &mut self,
        confidence: Confidence,
        candidate: TagValues,
        table: Option<TrackTable>,
        values: &mut TagValues,
        pending: &mut Vec<TagField>,
    ) -> Result<Vec<TagField>, &'static str> {
        self.check(confidence, &candidate)?;
        self.check_table(table.as_ref())?;
        let evidence = TagValues {
            album: candidate.album.clone(),
            album_artist: candidate.album_artist.clone(),
            date: candidate.date.as_deref().and_then(normalized_date),
            title: candidate.title.clone(),
            artist: candidate.artist.clone(),
            track: candidate.track,
            disc: candidate.disc,
            ..Default::default()
        };
        let mut provided = pending.clone();
        values.fill(candidate, pending);
        provided.retain(|field| !pending.contains(field));
        if !provided.is_empty() {
            self.locked = confidence == Confidence::Relaxed;
            self.releases.push(evidence);
            self.record_table(table);
        }
        Ok(provided)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relaxed_spelling_and_artist_credits_preserve_versions() {
        use MatchMode::*;
        assert!(same_artist("Ｓｉｎｇｅｒ × Guest", "singer, guest", Strict));
        assert!(same_artist("歌手 (Singer) feat. Guest", "Singer", Relaxed));
        assert!(!same_artist("Singer", "Singers", Relaxed));
        assert!(same_title("First–Light", "First-Light", Relaxed));
        assert!(!same_title("First–Light", "First-Light", Strict));
        assert!(same_title("Sunflower", "Sunflwer", Relaxed));
        assert!(!same_title("Sunflower", "Sunflower Live", Relaxed));
        assert!(!same_title("Sunflower 2", "Sunflower 3", Relaxed));
    }

    #[test]
    fn no_weak_or_missing_evidence_can_bridge_known_reissues() {
        let edition = |date: &str| TagValues {
            album: Some("Record".into()),
            date: Some(date.into()),
            ..Default::default()
        };
        let mut prior = Contributions::default();
        let add = |state: &mut Contributions, confidence, date| {
            state
                .take_fields(
                    confidence,
                    edition(date),
                    TrackTable::from_rows([(Some(1), Some(1), Some("Track"), None)].into_iter()),
                    &mut TagValues::default(),
                    &mut vec![TagField::Date],
                )
                .unwrap()
        };
        add(&mut prior, Confidence::Strict, "2004");
        add(&mut prior, Confidence::Strict, "2004-02");
        assert_eq!(
            prior.check(Confidence::Strict, &edition("2004-02-01")),
            Ok(())
        );
        assert_eq!(
            prior.check(Confidence::Strict, &edition("2004-03-01")),
            Err("different_release")
        );
        assert_eq!(
            prior.check(Confidence::Relaxed, &edition("2004")),
            Err("strict_match_required")
        );
        let mut weak = Contributions::default();
        add(&mut weak, Confidence::Relaxed, "2004");
        assert_eq!(
            weak.check(Confidence::Strict, &edition("2004")),
            Err("relaxed_release_locked")
        );
    }
}
