use std::path::Path;

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use utoipa::ToSchema;
use uuid::Uuid;

use super::refinement::{Catalog, EditableTags};
pub(crate) const INSUFFICIENT_EVIDENCE: &str = "insufficient_evidence";
pub(crate) const NO_MATCH: &str = "no_match";
pub(crate) const AMBIGUOUS_MATCH: &str = "ambiguous_match";

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    #[default]
    Strict,
    Relaxed,
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct TaggingOptions {
    /// Defaults to strict matching.
    #[serde(default)]
    pub match_mode: MatchMode,
    /// Defaults to filling missing tags only.
    #[serde(default)]
    pub overwrite: bool,
    /// Metadata source. Defaults to MusicBrainz.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub catalog: Option<Catalog>,
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct TagValues {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub album_artist: Option<String>,
    pub date: Option<String>,
    pub recording_id: Option<String>,
    pub release_id: Option<String>,
    pub lyrics: Option<String>,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub artwork: Option<Artwork>,
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artwork {
    pub mime: String,
    #[serde(with = "artwork_base64")]
    pub data: Vec<u8>,
}

mod artwork_base64 {
    use base64::{Engine, engine::general_purpose::STANDARD};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(data: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&base64::display::Base64Display::new(data, &STANDARD))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = std::borrow::Cow::<str>::deserialize(deserializer)?;
        STANDARD
            .decode(encoded.as_bytes())
            .map_err(D::Error::custom)
    }
}

#[derive(Default, Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SearchHints {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub album: Option<String>,
    pub track: Option<u32>,
    pub duration_ms: Option<u64>,
    pub recording_id: Option<String>,
    pub release_id: Option<String>,
}

impl SearchHints {
    pub fn with_filename(mut self, path: &str) -> Self {
        let Some(stem) = Path::new(path).file_stem().and_then(|stem| stem.to_str()) else {
            return self;
        };
        // More separators could indicate a track prefix or a multi-part name.
        let mut parts = stem.split(" - ").map(str::trim);
        let (Some(artist), Some(title), None) = (parts.next(), parts.next(), parts.next()) else {
            return self;
        };
        if artist.chars().any(char::is_alphabetic)
            && !is_track_prefix(artist)
            && !title.is_empty()
            && self.title.as_deref().is_none_or(|existing| {
                text(existing).is_none() || normalize(existing) == normalize(title)
            })
            && self.artist.as_deref().is_none_or(|existing| {
                text(existing).is_none() || normalize(existing) == normalize(artist)
            })
        {
            if self.artist.as_deref().and_then(text).is_none() {
                self.artist = Some(artist.to_owned());
            }
            if self.title.as_deref().and_then(text).is_none() {
                self.title = Some(title.to_owned());
            }
        }
        self
    }
}

fn is_track_prefix(value: &str) -> bool {
    value
        .to_ascii_lowercase()
        .strip_prefix("track")
        .is_some_and(|suffix| {
            let suffix = suffix.trim();
            !suffix.is_empty() && suffix.chars().all(|character| character.is_ascii_digit())
        })
}

pub(crate) struct MatchCriteria<'a> {
    pub title: Option<&'a str>,
    pub artist: Option<&'a str>,
    pub album: Option<&'a str>,
    pub recording_id: Option<Uuid>,
    pub release_id: Option<Uuid>,
    pub track: Option<u32>,
    pub duration_ms: Option<u64>,
    mode: MatchMode,
}

impl<'a> MatchCriteria<'a> {
    pub fn new(hints: &'a SearchHints, mode: MatchMode) -> Result<Self, &'static str> {
        let criteria = Self {
            title: hints.title.as_deref().and_then(text),
            artist: hints.artist.as_deref().and_then(text),
            album: hints.album.as_deref().and_then(text),
            recording_id: hints.recording_id.as_deref().and_then(text).and_then(mbid),
            release_id: hints.release_id.as_deref().and_then(text).and_then(mbid),
            track: hints.track.filter(|&track| track > 0),
            duration_ms: hints.duration_ms.filter(|&duration| duration > 0),
            mode,
        };
        let artistless_match = mode == MatchMode::Relaxed
            && criteria.album.is_some()
            && criteria.duration_ms.is_some();
        if criteria.recording_id.is_some()
            || (criteria.title.is_some()
                && (criteria.artist.is_some() || criteria.release_id.is_some() || artistless_match))
        {
            Ok(criteria)
        } else {
            Err(INSUFFICIENT_EVIDENCE)
        }
    }

    pub fn matches_recording(&self, id: Uuid, title: &str, artist: Option<&str>) -> bool {
        if let Some(expected) = self.recording_id {
            return expected == id;
        }
        self.title
            .is_some_and(|hint| self.mode.same_text(hint, title))
            && self
                .artist
                .is_none_or(|hint| artist.is_some_and(|actual| self.mode.same_text(hint, actual)))
    }

    pub fn matches_album(&self, album: &str) -> bool {
        self.release_id.is_some()
            || self
                .album
                .is_none_or(|hint| self.mode.same_text(hint, album))
    }

    pub fn matches_duration(&self, duration_ms: Option<u64>) -> bool {
        let tolerance = match self.mode {
            MatchMode::Strict => 2_500,
            MatchMode::Relaxed => 5_000,
        };
        self.duration_ms
            .zip(duration_ms.filter(|&duration| duration > 0))
            .is_none_or(|(expected, actual)| expected.abs_diff(actual) <= tolerance)
    }

    pub fn requires_track_duration(&self) -> bool {
        self.recording_id.is_none() && self.release_id.is_none() && self.artist.is_none()
    }

    pub fn matches_track(&self, position: u32) -> bool {
        self.recording_id.is_some() && self.release_id.is_some()
            || self.track.is_none_or(|track| track == position)
    }
}

impl MatchMode {
    pub(crate) fn matches_catalog_track(
        self,
        candidate: &EditableTags,
        title: &str,
        artist: &str,
        disc: Option<u32>,
        track: Option<u32>,
    ) -> bool {
        track.is_none_or(|n| candidate.track == Some(n))
            && disc.is_none_or(|n| candidate.disc == Some(n))
            && candidate
                .title
                .as_deref()
                .is_some_and(|s| self.same_text(title, s))
            && candidate
                .artist
                .as_deref()
                .is_some_and(|s| self.same_text(artist, s))
    }

    pub(crate) fn same_text(self, left: &str, right: &str) -> bool {
        let left = normalize(left);
        let right = normalize(right);
        if self == MatchMode::Strict || left == right {
            return !left.is_empty() && left == right;
        }
        // Retain accents, symbols, and word boundaries. Only fold common variants.
        fold_punctuation(&left) == fold_punctuation(&right)
    }
}

fn normalize(value: &str) -> String {
    let normalized: String = value.nfc().flat_map(char::to_lowercase).collect();
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn fold_punctuation(value: &str) -> String {
    value
        .chars()
        .map(|character| match character {
            '’' | '‘' | 'ʼ' => '\'',
            '–' | '—' | '‐' | '‑' => '-',
            '“' | '”' => '"',
            _ => character,
        })
        .collect()
}

pub(crate) fn text(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

fn mbid(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value).ok().filter(|id| !id.is_nil())
}

/// A second distinct release or position is ambiguous even if all displayed tags agree.
pub(crate) fn unique_candidate<T>(
    mut candidates: impl Iterator<Item = T>,
) -> Result<T, &'static str> {
    let first = candidates.next().ok_or(NO_MATCH)?;
    if candidates.next().is_some() {
        Err(AMBIGUOUS_MATCH)
    } else {
        Ok(first)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagging_defaults_are_strict_and_fill_only() {
        let options: TaggingOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(options, TaggingOptions::default());
        assert_eq!(
            serde_json::to_value(options).unwrap(),
            serde_json::json!({"match_mode": "strict", "overwrite": false}),
        );
    }

    #[test]
    fn artwork_uses_a_base64_string() {
        let artwork = Artwork {
            mime: "image/jpeg".into(),
            data: vec![255, 216, 255],
        };
        let encoded = serde_json::to_value(&artwork).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({"mime": "image/jpeg", "data": "/9j/"})
        );
        assert_eq!(serde_json::from_value::<Artwork>(encoded).unwrap(), artwork);
    }

    #[test]
    fn filename_uses_one_consistent_artist_title_pair() {
        let hints = SearchHints::default().with_filename("inbox/Björk - Jóga.flac");
        assert_eq!(hints.artist.as_deref(), Some("Björk"));
        assert_eq!(hints.title.as_deref(), Some("Jóga"));
        for path in [
            "01 - Jóga.flac",
            "Track 01 - Jóga.flac",
            "track01 - Jóga.flac",
            "01 - Björk - Jóga.flac",
        ] {
            assert_eq!(
                SearchHints::default().with_filename(path),
                SearchHints::default()
            );
        }
        let existing = SearchHints {
            title: Some("Different song".into()),
            ..Default::default()
        };
        assert_eq!(
            existing.clone().with_filename("Björk - Jóga.flac"),
            existing
        );
    }

    #[test]
    fn text_and_duration_checks_apply_in_both_modes() {
        let hints = SearchHints {
            title: Some("Café  d'Amour".into()),
            artist: Some("ARTIST".into()),
            duration_ms: Some(180_000),
            ..Default::default()
        };
        let id = Uuid::new_v4();
        let strict = MatchCriteria::new(&hints, MatchMode::Strict).unwrap();
        assert!(strict.matches_recording(id, "Cafe\u{301} d'Amour", Some("Artist")));
        assert!(!strict.matches_recording(id, "Café d’Amour", Some("Artist")));
        assert!(strict.matches_duration(Some(182_500)));
        assert!(!strict.matches_duration(Some(182_501)));
        let relaxed = MatchCriteria::new(&hints, MatchMode::Relaxed).unwrap();
        assert!(relaxed.matches_recording(id, "Café d’Amour", Some("Artist")));
        assert!(!relaxed.matches_recording(id, "Café d’Amour (Live)", Some("Artist")));
        assert!(relaxed.matches_duration(Some(185_000)));
        assert!(!relaxed.matches_duration(Some(185_001)));
    }

    #[test]
    fn title_alone_has_insufficient_evidence() {
        let hints = SearchHints {
            title: Some("Jóga".into()),
            ..Default::default()
        };
        assert!(matches!(
            MatchCriteria::new(&hints, MatchMode::Strict),
            Err(INSUFFICIENT_EVIDENCE)
        ));
        assert!(matches!(
            MatchCriteria::new(&hints, MatchMode::Relaxed),
            Err(INSUFFICIENT_EVIDENCE)
        ));
        assert_eq!(unique_candidate([1, 1].into_iter()), Err(AMBIGUOUS_MATCH));
    }
}
