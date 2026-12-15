use std::collections::HashSet;

use jiff::civil::Date;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use super::albums::AlbumTags;
use super::{MAX_COMPONENT_BYTES, MAX_PATH_BYTES, relative_component, sanitize, trim_component};
use crate::domain::quality::date_precision;

/// Embedded release evidence and its original display spelling.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseIdentity {
    release_id: Option<Box<str>>,
    title: Box<str>,
    artist: Option<Box<str>>,
    local_date: Option<Box<str>>,
    track_artist: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    naming_date: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    naming_artist: Option<Box<str>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    legacy_key: Option<Box<str>>,
}

impl ReleaseIdentity {
    pub fn normalized_title(&self) -> String {
        normalize(&self.title)
    }

    pub fn date(&self) -> Option<&str> {
        self.naming_date.as_deref().or(self.local_date.as_deref())
    }

    /// The index key preserves exact evidence, including date precision. Use
    /// same_release or compatible_set to compare evidence across different keys.
    pub fn key(&self) -> String {
        if let Some(id) = &self.release_id {
            return format!("mb:{id}");
        }
        let date = self.local_date.as_deref().and_then(normalized_date);
        let artist = self
            .artist
            .as_deref()
            .or_else(|| self.track_artist.as_deref().filter(|_| date.is_none()));
        tag_key(
            &self.normalized_title(),
            &artist.map(normalized_artist).unwrap_or_default(),
            date.as_deref(),
        )
    }

    pub fn matches_key(&self, key: &str) -> bool {
        self.legacy_key.as_deref() == Some(key) || self.key() == key
    }

    /// Enrich a path proposal with trusted release-date evidence. Local evidence
    /// and its key remain usable when an optional lookup stops returning a date.
    pub fn with_date(&self, date: Option<&str>) -> Self {
        let mut result = self.clone();
        if let Some((value, normalized)) =
            date.and_then(|value| Some((value.trim(), normalized_date(value)?)))
            && self
                .date()
                .and_then(normalized_date)
                .is_none_or(|existing| {
                    date_precision(&normalized, &existing).is_some_and(|order| order.is_gt())
                })
        {
            result.naming_date = Some(value.into());
        }
        result
    }

    pub(crate) fn with_artist(mut self, artist: Option<&str>) -> Self {
        if self.artist.is_none() {
            self.naming_artist = artist.and_then(clean).map(Into::into);
        }
        self
    }

    pub(crate) fn naming_artist(&self) -> Option<&str> {
        self.artist.as_deref().or(self.naming_artist.as_deref())
    }

    pub fn same_release(&self, other: &Self) -> bool {
        Self::compatible_set([self, other])
    }

    /// Check all evidence at once, since compatibility across absent tags and
    /// partial dates is not transitive.
    pub fn compatible_set<'a>(releases: impl IntoIterator<Item = &'a Self>) -> bool {
        Self::compatibility(releases).is_ok()
    }

    pub(super) fn compatibility<'a>(
        releases: impl IntoIterator<Item = &'a Self>,
    ) -> Result<(), ReleaseConflict> {
        let mut id = None;
        let mut unidentified = false;
        let mut titles = Consensus::default();
        let mut artists = Consensus::default();
        let mut dates = Consensus::default();
        let mut weak_artists = Consensus::default();
        let mut weak_count = 0;
        let mut unknown_artist = false;
        for release in releases {
            if let Some(release_id) = &release.release_id {
                if id.replace(release_id).is_some_and(|id| id != release_id) {
                    return Err(ReleaseConflict::Metadata);
                }
            } else {
                unidentified = true;
            }
            let title = release.normalized_title();
            titles.observe(Some(title), |a, b| a == b);
            let artist = release.artist.as_deref().map(normalized_artist);
            let date = release.date().and_then(normalized_date);
            if release.release_id.is_none() && artist.is_none() && date.is_none() {
                weak_count += 1;
                let track_artist = release.track_artist.as_deref().map(normalized_artist);
                unknown_artist |= track_artist.is_none();
                weak_artists.observe(track_artist, |a, b| a == b);
            }
            artists.observe(artist, |a, b| a == b);
            dates.observe(date, |a, b| date_precision(a, b).is_some());
        }
        if id.is_some() && !unidentified {
            return Ok(());
        }
        if titles.value.is_none()
            || titles.conflicts
            || artists.conflicts
            || (weak_count > 1 && (unknown_artist || weak_artists.conflicts))
        {
            return Err(ReleaseConflict::Metadata);
        }
        if dates.conflicts {
            return Err(ReleaseConflict::Date);
        }
        Ok(())
    }

    pub(crate) fn usable(&self) -> bool {
        self.release_id.is_some()
            || self.artist.is_some()
            || self.date().is_some()
            || self.track_artist.is_some()
    }

    pub(super) fn title(&self) -> &str {
        &self.title
    }

    pub(super) fn album_artist(&self) -> Option<&str> {
        self.artist.as_deref()
    }

    pub(super) fn track_artist(&self) -> Option<&str> {
        self.track_artist.as_deref()
    }

    pub(super) fn mbid(&self) -> Option<Uuid> {
        self.release_id.as_deref().and_then(mbid)
    }

    pub(super) fn summarize(
        &self,
        id: Option<Uuid>,
        artist: Option<&str>,
        date: Option<&str>,
    ) -> Self {
        Self {
            release_id: id.map(|id| id.to_string().into_boxed_str()),
            artist: artist.map(Into::into),
            local_date: date.map(Into::into),
            track_artist: self.track_artist.clone(),
            title: self.title.clone(),
            naming_date: None,
            naming_artist: None,
            legacy_key: self.legacy_key.clone(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReleaseConflict {
    Metadata,
    Date,
}

#[derive(Default)]
struct Consensus {
    value: Option<String>,
    conflicts: bool,
}

impl Consensus {
    fn observe(&mut self, value: Option<String>, agrees: impl Fn(&str, &str) -> bool) {
        if self.conflicts {
            return;
        }
        let Some(value) = value else { return };
        if let Some(current) = &self.value {
            self.conflicts = !agrees(current, &value);
            // Dates need their most precise compatible value for the next comparison.
            if current.len() >= value.len() || self.conflicts {
                return;
            }
        }
        self.value = Some(value);
    }
}

pub(super) fn clean(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

pub(crate) fn normalize(value: &str) -> String {
    let normalized: String = value.nfkc().flat_map(char::to_lowercase).collect();
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn normalized_artist(value: &str) -> String {
    let normalized = normalize(value).replace(" / ", ";").replace(" + ", ";");
    normalized
        .split([',', ';', '、', '&', '×'])
        .map(str::trim)
        .filter(|artist| !artist.is_empty())
        .collect::<Vec<_>>()
        .join("\0")
}

pub(crate) fn normalized_date(value: &str) -> Option<String> {
    let value = normalize(value).replace(['/', '_'], "-");
    let (year, month, day) = match value.as_bytes() {
        [_, _, _, _] => (&value[..], "01", "01"),
        [_, _, _, _, b'-', _, _] => (value.get(..4)?, value.get(5..)?, "01"),
        [_, _, _, _, b'-', _, _, b'-', _, _] => {
            (value.get(..4)?, value.get(5..7)?, value.get(8..)?)
        }
        _ => return None,
    };
    if year == "0000"
        || ![year, month, day]
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    Date::new(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?).ok()?;
    Some(value)
}

pub(super) fn mbid(value: &str) -> Option<Uuid> {
    Uuid::try_parse(value.trim()).ok().filter(|id| !id.is_nil())
}

fn tag_key(album: &str, artist: &str, date: Option<&str>) -> String {
    let mut digest = blake3::Hasher::new();
    for value in [album, artist, date.unwrap_or_default()] {
        digest.update(&(value.len() as u64).to_le_bytes());
        digest.update(value.as_bytes());
    }
    format!("tags:{}", digest.finalize().to_hex())
}

// A companion field can describe the first album alone, or supply one value
// per album. Multiple entries for a single album must describe one value.
fn detail(
    values: &[String],
    index: usize,
    count: usize,
    resolve: impl FnOnce(&[String]) -> Result<Option<&str>, ()>,
) -> Result<Option<&str>, ()> {
    match values {
        [] => Ok(None),
        [value] => Ok((index == 0).then(|| clean(value)).flatten()),
        values if values.len() == count => Ok(clean(&values[index])),
        _ if count == 1 => resolve(values),
        _ => Err(()),
    }
}

fn same_value(values: &[String], normalize: impl Fn(&str) -> String) -> Result<Option<&str>, ()> {
    let mut values = values.iter().filter_map(|value| clean(value));
    let first = values.next();
    if let Some(first) = first {
        let expected = normalize(first);
        if values.any(|value| normalize(value) != expected) {
            return Err(());
        }
    }
    Ok(first)
}

fn date_value(values: &[String]) -> Result<Option<&str>, ()> {
    let mut best: Option<(&str, String)> = None;
    for raw in values.iter().filter_map(|value| clean(value)) {
        let Some(date) = normalized_date(raw) else {
            continue;
        };
        if let Some((_, previous)) = &best
            && !date_precision(&date, previous).ok_or(())?.is_gt()
        {
            continue;
        }
        best = Some((raw, date));
    }
    Ok(best.map(|(raw, _)| raw))
}

pub(super) fn primary_date(tags: &AlbumTags) -> Option<&str> {
    detail(
        tags.release_dates.as_deref()?,
        0,
        tags.albums.len().max(1),
        date_value,
    )
    .ok()
    .flatten()
    .filter(|value| normalized_date(value).is_some())
}

pub(super) enum ReleaseEvidenceError {
    MissingAlbum,
    Ambiguous,
}

pub(super) struct ReleaseEvidence {
    pub identity: ReleaseIdentity,
    pub artist_ambiguous: bool,
    pub date_ambiguous: bool,
}

pub(super) fn release_evidence(
    tags: &AlbumTags,
) -> Result<Vec<ReleaseEvidence>, ReleaseEvidenceError> {
    let albums: Vec<_> = tags.albums.iter().map(|value| clean(value)).collect();
    if albums.iter().all(Option::is_none) {
        return Err(ReleaseEvidenceError::MissingAlbum);
    }
    let albums: Vec<_> = albums
        .into_iter()
        .collect::<Option<_>>()
        .ok_or(ReleaseEvidenceError::Ambiguous)?;
    let count = albums.len();

    let mut ids: Vec<_> = tags.release_ids.iter().map(|value| mbid(value)).collect();
    if ids.iter().all(Option::is_none) {
        ids = vec![None; count];
    } else if count == 1 {
        let first = ids[0];
        if ids.iter().any(|&id| id != first) {
            return Err(ReleaseEvidenceError::Ambiguous);
        }
        ids.truncate(1);
    } else if ids.len() != count {
        return Err(ReleaseEvidenceError::Ambiguous);
    }

    let track_artist = (count == 1 && !tags.compilation)
        .then(|| {
            same_value(&tags.track_artists, normalized_artist)
                .ok()
                .flatten()
        })
        .flatten()
        .filter(|value| !normalized_artist(value).is_empty());
    let release_dates = tags.release_dates.as_deref().unwrap_or_default();

    Ok(albums
        .into_iter()
        .zip(ids)
        .enumerate()
        .map(|(index, (album, id))| {
            let artist = detail(&tags.album_artists, index, count, |values| {
                same_value(values, normalized_artist)
            });
            let date = detail(release_dates, index, count, date_value);
            let legacy_key = if id.is_none() {
                let exact = |value: &str| value.to_owned();
                let old_artist = detail(&tags.album_artists, index, count, |values| {
                    same_value(values, exact)
                });
                let old_date = detail(&tags.dates, index, count, |values| {
                    same_value(values, exact)
                });
                let old_track_artist = track_artist
                    .and_then(|_| same_value(&tags.track_artists, exact).ok().flatten());
                match (old_artist, old_date) {
                    (Ok(artist), Ok(date)) => artist
                        .or(old_track_artist)
                        .map(|artist| tag_key(album, artist, date).into_boxed_str()),
                    _ => None,
                }
            } else {
                None
            };
            ReleaseEvidence {
                artist_ambiguous: artist.is_err(),
                date_ambiguous: date.is_err(),
                identity: ReleaseIdentity {
                    release_id: id.map(|id| id.to_string().into_boxed_str()),
                    title: album.into(),
                    artist: artist
                        .ok()
                        .flatten()
                        .filter(|value| !normalized_artist(value).is_empty())
                        .map(Into::into),
                    local_date: date
                        .ok()
                        .flatten()
                        .filter(|value| normalized_date(value).is_some())
                        .map(Into::into),
                    track_artist: track_artist.map(Into::into),
                    legacy_key,
                    naming_date: None,
                    naming_artist: None,
                },
            }
        })
        .collect())
}

impl ReleaseEvidence {
    pub(super) fn ambiguous_identity(&self) -> bool {
        self.identity.release_id.is_none() && (self.artist_ambiguous || self.date_ambiguous)
    }
}

/// Return the usable embedded releases, in placement order.
pub fn release_identities(tags: &AlbumTags) -> Vec<ReleaseIdentity> {
    let Ok(evidence) = release_evidence(tags) else {
        return Vec::new();
    };
    let mut keys = HashSet::new();
    evidence
        .into_iter()
        .filter(|evidence| !evidence.ambiguous_identity())
        .map(|evidence| evidence.identity)
        .filter(|release| release.usable() && keys.insert(release.key()))
        .collect()
}

fn contains_artist(path: &str, artist: &str) -> bool {
    fn words(value: &str) -> impl Iterator<Item = &str> {
        value
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
    }
    let path = normalize(path);
    let path: Vec<_> = words(&path).collect();
    let artist = normalize(artist);
    let artist: Vec<_> = words(&artist).collect();
    !artist.is_empty() && path.windows(artist.len()).any(|words| words == artist)
}

fn path_dates(path: &str) -> impl Iterator<Item = String> {
    path.split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_'))
        .map(|token| token.trim_matches(['-', '_']))
        .filter_map(normalized_date)
}

/// Generate successive readable alternatives for a full root-relative album
/// directory. The caller decides which candidate can safely be used.
pub fn album_candidate(
    proposed: &str,
    release: &ReleaseIdentity,
    attempt: usize,
) -> Option<String> {
    if proposed.len() > MAX_PATH_BYTES || !proposed.split('/').all(relative_component) {
        return None;
    }
    if attempt == 0 {
        return Some(proposed.into());
    }
    let (parent, original) = proposed.rsplit_once('/').unwrap_or(("", proposed));
    let parent_bytes = parent.len() + usize::from(!parent.is_empty());
    let limit = MAX_COMPONENT_BYTES.min(MAX_PATH_BYTES.checked_sub(parent_bytes)?);
    let original = trim_component(original);
    let minimum_stem = original.chars().next()?.len_utf8();
    let artist_stem = minimum_stem.max(original.len().min(limit / 2));
    let artist = release
        .naming_artist()
        .filter(|artist| !contains_artist(proposed, artist))
        .map(sanitize);
    let artist = artist.as_deref().map(trim_component).filter(|artist| {
        artist
            .chars()
            .next()
            .is_some_and(|first| artist_stem + " - ".len() + first.len_utf8() <= limit)
    });
    let date = release
        .date()
        .and_then(normalized_date)
        .filter(|date| minimum_stem + date.len() + " ()".len() <= limit)
        .filter(|date| !path_dates(proposed).any(|existing| existing.starts_with(date)));

    let artist_steps = usize::from(artist.is_some());
    let use_date = attempt > artist_steps && date.is_some();
    let details = artist_steps + usize::from(use_date);
    let number = if attempt <= details {
        String::new()
    } else {
        format!(" ({})", (attempt - details).checked_add(1)?)
    };

    let mut leaf = original.to_owned();
    let date = if let Some(date) = date
        .as_deref()
        .filter(|date| use_date && minimum_stem + date.len() + " ()".len() + number.len() <= limit)
    {
        // Replace an explicit partial date while keeping the album's title.
        if let Some(old) = path_dates(original).find(|old| date.starts_with(old))
            && let Some((at, len)) = [format!("({old})"), format!("[{old}]")]
                .into_iter()
                .filter(|marker| !release.title().contains(marker))
                .find_map(|marker| leaf.find(&marker).map(|at| (at, marker.len())))
        {
            let start = leaf[..at].trim_end().len();
            leaf.replace_range(start..at + len, "");
        }
        format!(" ({date})")
    } else {
        String::new()
    };
    let available = limit.checked_sub(date.len() + number.len())?;
    let minimum = leaf
        .chars()
        .next()?
        .len_utf8()
        .max(leaf.len().min(available / 2));
    let artist = artist
        .and_then(|artist| {
            let budget = available.checked_sub(minimum + " - ".len())?;
            let artist = trim_component(&artist[..artist.floor_char_boundary(budget)]);
            (!artist.is_empty()).then(|| format!(" - {artist}"))
        })
        .unwrap_or_default();
    let stem_limit = available.checked_sub(artist.len())?;
    let stem = trim_component(&leaf[..leaf.floor_char_boundary(stem_limit)]);
    let leaf = format!("{stem}{artist}{date}{number}");
    (!stem.is_empty() && relative_component(&leaf)).then(|| super::albums::join(parent, &leaf))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: &str = "ce8bc458-d683-4ae3-a1f1-e0a17b0f07d8";
    const OTHER: &str = "1f2a8d0f-2124-4c24-b8d0-c7f59e4510b1";

    fn release(title: &str, artist: &str, date: &str, id: &str) -> ReleaseIdentity {
        release_identities(&AlbumTags {
            albums: vec![title.into()],
            album_artists: vec![artist.into()],
            dates: vec![date.into()],
            release_dates: Some(vec![date.into()]),
            release_ids: vec![id.into()],
            ..Default::default()
        })
        .pop()
        .expect("release evidence")
    }

    #[test]
    fn mbids_override_local_spelling_but_one_missing_id_uses_tags() {
        let primary = release("Ａｌｂｕｍ", "First / Second", "2017", FIRST);
        let retitled = release("New Title", "Other Artist", "2024-01-01", FIRST);
        let unidentified = release(" album ", "first、second", "2017-03-03", "");
        let different = release("Album", "First & Second", "2017", OTHER);
        assert!(primary.same_release(&retitled));
        assert!(primary.same_release(&unidentified));
        assert!(!primary.same_release(&different));
        assert!(!ReleaseIdentity::compatible_set([
            &primary,
            &unidentified,
            &different
        ]));
        assert_eq!(primary.normalized_title(), "album");
        assert!(primary.matches_key(&format!("mb:{FIRST}")));
    }

    #[test]
    fn compatible_weak_evidence_cannot_bridge_conflicting_releases() {
        let year = release(" Best  Of ", "Artist", "2017", "");
        let missing = release("Ｂｅｓｔ Of", "Artist", "", "");
        let first = release("Best of", "Artist", "2017-03-03", "");
        let second = release("Best Of", "Artist", "2017-05-01", "");
        let month = release("Best Of", "Artist", "2017-03", "");
        let best_deluxe = release("Best Of (Deluxe)", "Artist", "2017", "");
        assert_eq!(year.normalized_title(), "best of");
        assert!(year.same_release(&first));
        assert!(month.same_release(&first));
        assert!(!month.same_release(&second));
        assert!(!year.same_release(&best_deluxe));
        for releases in [
            [&year, &first, &missing, &second],
            [&missing, &first, &second, &year],
            [&second, &year, &missing, &first],
        ] {
            assert!(!ReleaseIdentity::compatible_set(releases));
        }
    }

    #[test]
    fn known_naming_dates_refine_comparison_without_changing_the_key() {
        let baseline = release("Best Of", "Artist", "2017", "");
        let month = baseline.with_date(Some("2017-03"));
        let precise = month.with_date(Some("2017-03-03"));
        let other = baseline.with_date(Some("2017-05-01"));
        assert_eq!(precise.date(), Some("2017-03-03"));
        assert_eq!(precise.key(), baseline.key());
        assert!(!precise.same_release(&other));
        assert!(precise.same_release(&baseline));
        assert_eq!(precise.with_date(None), precise);
        assert_eq!(precise.with_date(Some("2017-03-30")), precise);
        assert_eq!(precise.with_date(Some("2017-02-29")), precise);
        let stored = serde_json::to_string(&precise).unwrap();
        assert_eq!(
            serde_json::from_str::<ReleaseIdentity>(&stored).unwrap(),
            precise
        );
    }

    #[test]
    fn recording_year_is_only_usable_for_recognizing_a_legacy_key() {
        let tags = AlbumTags {
            albums: vec!["Ａlbum".into()],
            album_artists: vec!["Artist".into()],
            dates: vec!["2017".into()],
            release_dates: Some(vec![]),
            ..Default::default()
        };
        let identity = &release_identities(&tags)[0];
        assert_eq!(identity.date(), None);
        assert!(identity.matches_key(&tag_key("Ａlbum", "Artist", Some("2017"))));
        assert!(identity.matches_key(&tag_key("album", "artist", None)));
        assert!(
            release_identities(&AlbumTags {
                albums: vec!["Album".into()],
                dates: vec!["2017".into()],
                ..Default::default()
            })
            .is_empty()
        );
    }

    #[test]
    fn album_candidates_use_readable_details_then_incrementing_numbers() {
        let release = release("Greatest Hits", "Artist", "2001-05-16", "");
        for (base, expected) in [
            (
                "Archive/Greatest Hits",
                vec![
                    "Archive/Greatest Hits",
                    "Archive/Greatest Hits - Artist",
                    "Archive/Greatest Hits - Artist (2001-05-16)",
                    "Archive/Greatest Hits - Artist (2001-05-16) (2)",
                    "Archive/Greatest Hits - Artist (2001-05-16) (3)",
                ],
            ),
            (
                "Archive/Greatest Hits (2001-05-16)",
                vec![
                    "Archive/Greatest Hits (2001-05-16)",
                    "Archive/Greatest Hits (2001-05-16) - Artist",
                    "Archive/Greatest Hits (2001-05-16) - Artist (2)",
                ],
            ),
            (
                "Archive/Artist/Greatest Hits (2001)",
                vec![
                    "Archive/Artist/Greatest Hits (2001)",
                    "Archive/Artist/Greatest Hits (2001-05-16)",
                    "Archive/Artist/Greatest Hits (2001-05-16) (2)",
                ],
            ),
        ] {
            for (attempt, expected) in expected.into_iter().enumerate() {
                assert_eq!(
                    album_candidate(base, &release, attempt).as_deref(),
                    Some(expected)
                );
            }
        }
        assert!(album_candidate("../Greatest Hits", &release, 1).is_none());
        let parent = "p/".repeat((MAX_PATH_BYTES - 5) / 2);
        let candidate = album_candidate(&format!("{parent}Album"), &release, 1).unwrap();
        assert_eq!(candidate, format!("{parent}A (2)"));
    }

    #[test]
    fn candidate_truncation_keeps_the_suffix_and_respects_both_utf8_budgets() {
        let release = release("Album", &"影".repeat(180), "2017-03-03", "");
        let near_path_limit = "p/".repeat((MAX_PATH_BYTES - 90) / 2);
        for parent in ["Library", near_path_limit.trim_end_matches('/')] {
            let bytes = (MAX_PATH_BYTES - parent.len() - 1).min(MAX_COMPONENT_BYTES);
            let leaf = "海".repeat(bytes / 3);
            let base = format!("{parent}/{leaf}");
            let candidate = album_candidate(&base, &release, 3).unwrap();
            let (actual_parent, actual_leaf) = candidate.rsplit_once('/').unwrap();
            assert_eq!(actual_parent, parent);
            assert!(candidate.len() <= MAX_PATH_BYTES);
            assert!(actual_leaf.len() <= MAX_COMPONENT_BYTES);
            assert!(actual_leaf.ends_with("(2017-03-03) (2)"));
            assert!(actual_leaf.starts_with("海"));
        }
    }
}
