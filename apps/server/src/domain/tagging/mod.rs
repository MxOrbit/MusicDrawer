use std::path::Path;

use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;
use utoipa::{
    ToSchema,
    openapi::{ObjectBuilder, RefOr, Schema, Type},
};
use uuid::Uuid;

use super::{
    matching::{same_artist, same_title},
    media::Media,
    organization::normalized_date,
    refinement::{Catalog, EditableTags},
    source_cache::{Confidence, compatible_dates},
};
pub(crate) const INSUFFICIENT_EVIDENCE: &str = "insufficient_evidence";
pub(crate) const NO_MATCH: &str = "no_match";
pub(crate) const AMBIGUOUS_MATCH: &str = "ambiguous_match";
const EXACT_NAME: u8 = 4;
const CORROBORATION: u8 = 2;
const MIN_RELAXED_SUPPORT: u8 = EXACT_NAME + CORROBORATION;
const CLEAR_LEAD: u8 = 3;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum MatchMode {
    #[default]
    Strict,
    Relaxed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TagField {
    Genre,
    Composer,
    Lyricist,
    Conductor,
    Isrc,
    Publisher,
    Copyright,
    Title,
    Artist,
    Album,
    AlbumArtist,
    Date,
    Track,
    Disc,
    RecordingId,
    ReleaseId,
    Lyrics,
    Artwork,
}

impl TagField {
    /// Fields supported by automatic provider lookups.
    pub const ALL: [Self; 11] = [
        Self::Title,
        Self::Artist,
        Self::Album,
        Self::AlbumArtist,
        Self::Date,
        Self::Track,
        Self::Disc,
        Self::RecordingId,
        Self::ReleaseId,
        Self::Lyrics,
        Self::Artwork,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Genre => "genre",
            Self::Composer => "composer",
            Self::Lyricist => "lyricist",
            Self::Conductor => "conductor",
            Self::Isrc => "isrc",
            Self::Publisher => "publisher",
            Self::Copyright => "copyright",
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::AlbumArtist => "album_artist",
            Self::Date => "date",
            Self::Track => "track",
            Self::Disc => "disc",
            Self::RecordingId => "recording_id",
            Self::ReleaseId => "release_id",
            Self::Lyrics => "lyrics",
            Self::Artwork => "artwork",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TaggingOptions {
    /// Metadata sources in priority order.
    pub catalogs: Vec<Catalog>,
    pub fields: Vec<TagField>,
    /// Defaults to strict matching.
    #[serde(default)]
    pub match_mode: MatchMode,
    /// Defaults to filling missing tags only.
    #[serde(default)]
    pub overwrite: bool,
    #[schema(schema_with = prefer_cache_schema)]
    pub prefer_cache: bool,
}

// Keep the field optional in generated clients. A schema default makes
// openapi-typescript treat an otherwise optional property as required.
fn prefer_cache_schema() -> RefOr<Schema> {
    ObjectBuilder::new()
        .schema_type(Type::Boolean)
        .description(Some(
            "Read valid source cache entries first. Defaults to true.",
        ))
        .into()
}

impl Default for TaggingOptions {
    fn default() -> Self {
        Self::defaults_for(&[])
    }
}

impl TaggingOptions {
    pub fn defaults_for(available: &[Catalog]) -> Self {
        let mut catalogs = vec![Catalog::Musicbrainz];
        if available.contains(&Catalog::Discogs) {
            catalogs.push(Catalog::Discogs);
        }
        Self {
            catalogs,
            fields: TagField::ALL.to_vec(),
            match_mode: MatchMode::Strict,
            overwrite: false,
            prefer_cache: true,
        }
    }

    pub fn valid_for(&self, available: &[Catalog]) -> bool {
        fn unique_nonempty<T: PartialEq>(list: &[T], max: usize) -> bool {
            !list.is_empty()
                && list.len() <= max
                && list
                    .iter()
                    .enumerate()
                    .all(|(i, value)| !list[..i].contains(value))
        }

        unique_nonempty(&self.catalogs, available.len())
            && unique_nonempty(&self.fields, TagField::ALL.len())
            && self
                .fields
                .iter()
                .all(|field| TagField::ALL.contains(field))
            && self
                .catalogs
                .iter()
                .all(|catalog| available.contains(catalog))
    }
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

impl From<&EditableTags> for TagValues {
    fn from(track: &EditableTags) -> Self {
        Self {
            title: track.title.clone(),
            artist: track.artist.clone(),
            album: track.album.clone(),
            album_artist: track.album_artist.clone(),
            date: track.date.clone(),
            recording_id: track.recording_id.clone(),
            release_id: track.release_id.clone(),
            track: track.track,
            disc: track.disc,
            ..Default::default()
        }
    }
}

impl TagValues {
    /// Take only usable values from this source, preserving earlier choices.
    pub(crate) fn fill(&mut self, mut incoming: Self, pending: &mut Vec<TagField>) {
        pending.retain(|field| match field {
            TagField::Genre
            | TagField::Composer
            | TagField::Lyricist
            | TagField::Conductor
            | TagField::Isrc
            | TagField::Publisher
            | TagField::Copyright => true,
            TagField::Title => take_text(&mut self.title, &mut incoming.title),
            TagField::Artist => take_text(&mut self.artist, &mut incoming.artist),
            TagField::Album => take_text(&mut self.album, &mut incoming.album),
            TagField::AlbumArtist => take_text(&mut self.album_artist, &mut incoming.album_artist),
            TagField::Date => take_text(&mut self.date, &mut incoming.date),
            TagField::Track => take_value(&mut self.track, incoming.track.filter(|n| *n > 0)),
            TagField::Disc => take_value(&mut self.disc, incoming.disc.filter(|n| *n > 0)),
            TagField::RecordingId => take_text(&mut self.recording_id, &mut incoming.recording_id),
            TagField::ReleaseId => take_text(&mut self.release_id, &mut incoming.release_id),
            TagField::Lyrics => take_value(
                &mut self.lyrics,
                incoming
                    .lyrics
                    .take()
                    .filter(|value| lyrics_have_body(value)),
            ),
            TagField::Artwork => take_value(
                &mut self.artwork,
                incoming
                    .artwork
                    .take()
                    .filter(|artwork| !artwork.data.is_empty()),
            ),
        });
    }
}

// retain's predicate is true when the field is still pending.
fn take_value<T>(target: &mut Option<T>, value: Option<T>) -> bool {
    if let Some(value) = value {
        *target = Some(value);
        false
    } else {
        true
    }
}

fn take_text(target: &mut Option<String>, value: &mut Option<String>) -> bool {
    take_value(target, value.take().filter(|value| text(value).is_some()))
}

pub(crate) fn lyrics_have_body(lyrics: &str) -> bool {
    use crate::domain::lyrics::{LyricState, classify};

    classify(lyrics, "lrc") == LyricState::Valid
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
    pub release_date: Option<&'a str>,
    pub album_artist: Option<&'a str>,
    pub disc: Option<u32>,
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
        let criteria = Self::from_hints(hints, mode);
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

    pub(crate) fn from_hints(hints: &'a SearchHints, mode: MatchMode) -> Self {
        Self {
            release_date: None,
            album_artist: None,
            disc: None,
            title: hints.title.as_deref().and_then(text),
            artist: hints.artist.as_deref().and_then(text),
            album: hints.album.as_deref().and_then(text),
            recording_id: hints.recording_id.as_deref().and_then(text).and_then(mbid),
            release_id: hints.release_id.as_deref().and_then(text).and_then(mbid),
            track: hints.track.filter(|&track| track > 0),
            duration_ms: hints.duration_ms.filter(|&duration| duration > 0),
            mode,
        }
    }

    pub(crate) fn with_edition(mut self, media: &'a Media, date: Option<&'a str>) -> Self {
        self.release_date = date;
        self.disc = media.disc;
        self.album_artist = media.album_artist.as_deref().and_then(text);
        self
    }

    pub fn matches_recording(&self, id: Uuid, title: &str, artist: Option<&str>) -> bool {
        if let Some(expected) = self.recording_id {
            return expected == id;
        }
        self.title
            .is_some_and(|hint| same_title(hint, title, self.mode))
            && self.artist.is_none_or(|hint| {
                artist.is_some_and(|actual| same_artist(hint, actual, self.mode))
            })
    }

    pub fn matches_album(&self, album: &str) -> bool {
        self.release_id.is_some()
            || self
                .album
                .is_none_or(|hint| same_title(hint, album, self.mode))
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

    pub(crate) fn grade(
        &self,
        values: &TagValues,
        duration: Option<u64>,
        trusted_album: bool,
        trusted_song: bool,
    ) -> Option<TrackGrade> {
        let mut proof = TrackProof::default();
        if !trusted_album {
            if let Some(title) = self.album {
                proof.compare(title, values.album.as_deref()?, same_title, EXACT_NAME)?;
            }
            if let Some((local, remote)) = self.album_artist.zip(values.album_artist.as_deref()) {
                proof.compare(local, remote, same_artist, CORROBORATION)?;
            }
            if !compatible_dates(self.release_date, values.date.as_deref()) {
                return None;
            }
            if self.release_date.and_then(normalized_date).is_some()
                && values.date.as_deref().and_then(normalized_date).is_some()
            {
                proof.support += CORROBORATION;
            }
        } else {
            proof.support += MIN_RELAXED_SUPPORT;
        }
        if !trusted_song {
            proof.compare(
                self.title?,
                values.title.as_deref()?,
                same_title,
                EXACT_NAME,
            )?;
            if let Some(artist) = self.artist {
                proof.compare(artist, values.artist.as_deref()?, same_artist, EXACT_NAME)?;
            } else if !trusted_album {
                self.album?;
                self.duration_ms.zip(duration)?;
                proof.relaxed = true;
            }
        } else {
            proof.support += MIN_RELAXED_SUPPORT;
        }
        if !trusted_song || !trusted_album {
            for (local, remote) in [(self.track, values.track), (self.disc, values.disc)] {
                match (local, remote) {
                    (Some(expected), Some(actual)) if expected != actual => return None,
                    (Some(_), None) => proof.relaxed = true,
                    _ => {}
                }
            }
            if self.track.zip(values.track).is_some() {
                proof.support += CORROBORATION;
            }
        }
        if let Some((local, remote)) = self.duration_ms.zip(duration) {
            if !self.matches_duration(duration) {
                return None;
            }
            if local.abs_diff(remote) > 2_500 {
                proof.relaxed = true;
            } else {
                proof.support += 1;
            }
        }
        if !proof.relaxed {
            Some(TrackGrade::Strict)
        } else if self.mode == MatchMode::Relaxed {
            Some(TrackGrade::Relaxed(proof.support))
        } else {
            None
        }
    }
}

#[derive(Default)]
struct TrackProof {
    support: u8,
    relaxed: bool,
}

impl TrackProof {
    fn compare(
        &mut self,
        local: &str,
        remote: &str,
        equal: fn(&str, &str, MatchMode) -> bool,
        weight: u8,
    ) -> Option<()> {
        if equal(local, remote, MatchMode::Strict) {
            self.support += weight;
        } else if equal(local, remote, MatchMode::Relaxed) {
            self.relaxed = true;
        } else {
            return None;
        }
        Some(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TrackGrade {
    Relaxed(u8),
    Strict,
}

impl TrackGrade {
    pub(crate) const SAVED_RELAXED: Self = Self::Relaxed(MIN_RELAXED_SUPPORT);

    pub(crate) fn confidence(self) -> Confidence {
        match self {
            Self::Relaxed(_) => Confidence::Relaxed,
            Self::Strict => Confidence::Strict,
        }
    }
}

pub(crate) struct TrackChoices<T> {
    best: Option<(TrackGrade, T)>,
    runner_up: Option<TrackGrade>,
}

impl<T> TrackChoices<T> {
    pub(crate) fn new() -> Self {
        Self {
            best: None,
            runner_up: None,
        }
    }

    pub(crate) fn consider(&mut self, grade: TrackGrade, candidate: T) {
        if self
            .best
            .as_ref()
            .is_none_or(|(current, _)| *current < grade)
        {
            self.runner_up = self.best.replace((grade, candidate)).map(|(rank, _)| rank);
        } else {
            self.runner_up = self.runner_up.max(Some(grade));
        }
    }

    pub(crate) fn finish(self) -> Result<T, &'static str> {
        let (grade, candidate) = self.best.ok_or(NO_MATCH)?;
        match (grade, self.runner_up) {
            (TrackGrade::Strict, Some(TrackGrade::Strict)) => Err(AMBIGUOUS_MATCH),
            (TrackGrade::Relaxed(best), Some(TrackGrade::Relaxed(next)))
                if best - next < CLEAR_LEAD =>
            {
                Err(AMBIGUOUS_MATCH)
            }
            (TrackGrade::Relaxed(best), _) if best < MIN_RELAXED_SUPPORT => {
                Err(INSUFFICIENT_EVIDENCE)
            }
            _ => Ok(candidate),
        }
    }
}

impl MatchMode {
    pub(crate) fn same_text(self, left: &str, right: &str) -> bool {
        same_title(left, right, self)
    }
}

fn normalize(value: &str) -> String {
    let normalized: String = value.nfc().flat_map(char::to_lowercase).collect();
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn text(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty()).then_some(value)
}

fn mbid(value: &str) -> Option<Uuid> {
    Uuid::parse_str(value).ok().filter(|id| !id.is_nil())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagging_defaults_are_strict_and_fill_only() {
        let options: TaggingOptions = serde_json::from_str("{}").unwrap();
        assert_eq!(options, TaggingOptions::default());
        let encoded = serde_json::to_value(options).unwrap();
        assert_eq!(encoded["catalogs"], serde_json::json!(["musicbrainz"]));
        assert_eq!(encoded["fields"], serde_json::json!(TagField::ALL));
        assert_eq!(encoded["match_mode"], "strict");
        assert_eq!(encoded["overwrite"], false);
        assert_eq!(encoded["prefer_cache"], true);
    }

    #[test]
    fn cache_preference_is_optional_on_input_and_serializes_false() {
        use utoipa::PartialSchema;

        let schema = serde_json::to_value(TaggingOptions::schema()).unwrap();
        assert!(
            schema["required"]
                .as_array()
                .is_none_or(|fields| !fields.iter().any(|field| field == "prefer_cache"))
        );
        assert_eq!(schema["properties"]["prefer_cache"]["type"], "boolean");
        assert!(
            schema["properties"]["prefer_cache"]
                .get("default")
                .is_none()
        );

        let options: TaggingOptions = serde_json::from_str(r#"{"prefer_cache":false}"#).unwrap();
        assert!(!options.prefer_cache);
        assert_eq!(
            serde_json::to_value(options).unwrap()["prefer_cache"],
            false
        );
    }

    #[test]
    fn defaults_follow_available_catalogs_and_reject_empty_or_duplicate_selections() {
        let available = [Catalog::Musicbrainz, Catalog::Qqmusic, Catalog::Discogs];
        let mut options = TaggingOptions::defaults_for(&available);
        assert_eq!(options.catalogs, [Catalog::Musicbrainz, Catalog::Discogs]);
        assert!(options.valid_for(&available));
        assert!(!options.valid_for(&available[..2]));
        options.catalogs.push(Catalog::Musicbrainz);
        assert!(!options.valid_for(&available));
        options.catalogs = vec![Catalog::Qqmusic, Catalog::Musicbrainz];
        options.fields.push(TagField::Title);
        assert!(!options.valid_for(&available));
        options.fields.clear();
        assert!(!options.valid_for(&available));
        options.fields.push(TagField::Lyrics);
        assert!(options.valid_for(&available));
        let encoded = serde_json::to_value(&options).unwrap();
        assert_eq!(
            serde_json::from_value::<TaggingOptions>(encoded).unwrap(),
            options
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
        let mut choices = TrackChoices::new();
        choices.consider(TrackGrade::Strict, 1);
        choices.consider(TrackGrade::Strict, 1);
        assert_eq!(choices.finish(), Err(AMBIGUOUS_MATCH));
    }
}
